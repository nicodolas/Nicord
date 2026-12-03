//! External data via HTTP (idea #5): `UtilityCallApi` nodes fetch
//! JSON over HTTPS and feed one field into a template variable.
//!
//! Security posture (the URL is user-configured, for their own
//! machine — the user is responsible for what they point Nicord
//! at, but the fetch itself is fenced):
//!
//! - HTTPS only. HTTP, userinfo, and malformed URLs are rejected
//!   before any request.
//! - Optional host allowlist: when non-empty, the URL's host must
//!   match it (exact, or a leading-dot suffix entry).
//! - SSRF fence (PR-03): the host is resolved BEFORE the fetch
//!   and every resolved address must be a public IP — loopback,
//!   private, link-local, CGNAT, multicast, and other special
//!   addresses are rejected, so `localhost`, cloud metadata
//!   (`169.254.169.254`), and internal services cannot be reached
//!   even when the allowlist is empty, and DNS rebinding to a
//!   private address is caught at resolve time. The connection is
//!   then pinned to the first validated address (follow-up
//!   T-PR3-02, reqwest `resolve`), so DNS cannot change between
//!   the check and the connect; proxies are disabled for the API
//!   client (T-PR3-03), so a configured proxy cannot route around
//!   the fence either. Redirects are followed manually (max 10)
//!   and every hop is re-validated and re-pinned the same way.
//! - One overall deadline (default 10 s, clamped to 1–60 s)
//!   covers DNS, every redirect hop, and the body read
//!   (follow-up T-PR3-04), plus a 1 MiB response cap enforced
//!   while streaming — a huge or hanging response can never stall
//!   the engine or exhaust memory. Extracted values are capped at
//!   2000 characters (Discord's message limit, T-PR3-05).
//! - No credentials are ever attached (no auth headers, no
//!   cookies); the URL itself may carry an API key, so it is
//!   stored via the secret store, never logged, and never echoed
//!   in error messages — errors name the host at most.
//! - The response body is never logged or echoed: only the
//!   extracted field value reaches the template.

use crate::discord::reqwest_error;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// Default per-fetch timeout in seconds.
pub const DEFAULT_API_TIMEOUT_SECS: u64 = 10;
/// Maximum response body accepted, in bytes (1 MiB).
pub const API_MAX_BYTES: usize = 1024 * 1024;
/// Maximum rendered value returned to a template, in characters
/// (PR-03 / B4-D18): an empty path returning a whole 1 MiB JSON
/// document used to flow straight into a template variable.
/// Follow-up T-PR3-05: 2000, matching Discord's message limit,
/// so an API value is never silently cut later by
/// `sanitize_content` — what the template sees is what is sent.
pub const API_MAX_VALUE_CHARS: usize = 2000;

/// Clamp a per-fetch timeout into the documented 1–60 s range
/// (PR-03 / B4-D18: the old code only clamped the lower bound).
pub fn clamp_api_timeout(timeout_secs: u64) -> u64 {
    timeout_secs.clamp(1, 60)
}

/// Whether an IP address is a public, globally-routable address
/// (PR-03 / B4-D01, extended in follow-up T-PR3-01). Everything
/// else — loopback, private (RFC 1918), link-local, CGNAT
/// (100.64/10), multicast, broadcast, documentation,
/// benchmarking, reserved, unique-local and link-local IPv6,
/// IPv4-mapped or IPv4-compatible IPv6 of any of those — is
/// rejected for API fetches.
///
/// `IpAddr::is_global` is NOT stable on this toolchain
/// (Rust 1.100 still gates it behind the `ip` feature), so the
/// IANA special-purpose registries are classified by hand here.
/// Every range below is a range with no globally-routable unicast
/// in it; the "good" test cases pin the public side.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_unspecified()
                || v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || v.is_broadcast()
                || v.is_multicast()
                || v.is_documentation()
                // Benchmarking 198.18.0.0/15, reserved 240.0.0.0/4
                // and CGNAT 100.64.0.0/10 have no stable std
                // helpers yet, so they are checked by octets.
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240
                || (o[0] == 100 && (64..=127).contains(&o[1]))
                // "This network" is the whole 0.0.0.0/8, not just
                // 0.0.0.0 (T-PR3-01: 0.1.2.3 used to pass).
                || o[0] == 0
                // IANA special-purpose 192.0.0.0/24 (service
                // continuity prefix, dummy/anycast addresses,
                // NAT64 well-known prefix) and the AS112 / AMT /
                // 6to4-relay /24s: no globally-routable unicast
                // lives in any of them (T-PR3-01: 192.0.0.1
                // used to pass).
                || (o[0] == 192
                    && ((o[1] == 0 && o[2] == 0)
                        || (o[1] == 31 && o[2] == 196)
                        || (o[1] == 52 && o[2] == 193)
                        || (o[1] == 88 && o[2] == 99)
                        || (o[1] == 175 && o[2] == 48))))
        }
        IpAddr::V6(v) => {
            // IPv4-mapped (::ffff:a.b.c.d) and IPv4-compatible
            // (::a.b.c.d) addresses are classified by the IPv4
            // they embed (T-PR3-01: ::127.0.0.1 used to pass).
            if let Some(v4) = v.to_ipv4() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let s = v.segments();
            let first = s[0];
            !(v.is_unspecified()
                || v.is_loopback()
                || v.is_multicast()
                || (0xfc00..0xfe00).contains(&first)
                || (0xfe80..0xfec0).contains(&first)
                // Deprecated site-local fec0::/10 (T-PR3-01).
                || (first & 0xffc0) == 0xfec0
                || (first == 0x2001 && s[1] == 0x0db8)
                // Teredo 2001::/32, benchmarking 2001:2::/48,
                // ORCHIDv1 2001:10::/28 (T-PR3-01: 2001:2::1
                // used to pass).
                || (first == 0x2001 && s[1] == 0)
                || (first == 0x2001 && s[1] == 2)
                || (first == 0x2001 && (s[1] & 0xfff0) == 0x0010)
                // 6to4 2002::/16 (embeds an IPv4 address),
                // discard-only 100::/64, NAT64 well-known prefix
                // 64:ff9b::/96 and its local-use sibling
                // 64:ff9b:1::/48 (T-PR3-01).
                || first == 0x2002
                || (first == 0x0100 && s[1] == 0)
                || (first == 0x0064 && s[1] == 0xff9b))
        }
    }
}

/// Resolve `host` and return every resolved address, after
/// checking each one is public (PR-03 / B4-D01, follow-up
/// T-PR3-02). Literal IPs are checked directly; hostnames go
/// through DNS. A name that does not resolve, resolves to no
/// address, or resolves to any non-public address is an error —
/// never a silent pass. Callers pin the connection to the first
/// returned address, so DNS cannot change between the check and
/// the connect.
pub async fn resolve_public_addrs(host: &str) -> Result<Vec<IpAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_public_ip(ip) {
            return Ok(vec![ip]);
        }
        return Err(format!(
            "host '{host}' là địa chỉ IP nội bộ — bị chặn để chống SSRF"
        ));
    }
    let addrs = tokio::net::lookup_host((host, 443))
        .await
        .map_err(|_| format!("không phân giải được host '{host}'"))?;
    let mut out = Vec::new();
    for addr in addrs {
        let ip = addr.ip();
        if !is_public_ip(ip) {
            return Err(format!(
                "host '{host}' phân giải về địa chỉ IP nội bộ — bị chặn để chống SSRF"
            ));
        }
        out.push(ip);
    }
    if out.is_empty() {
        return Err(format!("host '{host}' không phân giải được địa chỉ nào"));
    }
    Ok(out)
}

/// Extract one value from a JSON document via a dot path
/// (`weather.temp`, array indices as numbers: `items.0.name`).
/// An empty path returns the whole document. Any missing key,
/// out-of-range index, or malformed segment returns None.
pub fn extract_json_path<'a>(
    value: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    if path.is_empty() {
        return Some(value);
    }
    let mut current = value;
    for segment in path.split('.') {
        if segment.is_empty() {
            return None;
        }
        if let Ok(index) = segment.parse::<usize>() {
            // Numeric segments index arrays only — an object key
            // that happens to be numeric is not matched, so a
            // path cannot silently mean two things.
            current = current.as_array()?.get(index)?;
        } else {
            current = current.as_object()?.get(segment)?;
        }
    }
    Some(current)
}

/// Render an extracted JSON value as template text: strings
/// as-is, numbers/booleans in plain form, null as empty, and
/// objects/arrays as compact JSON.
pub fn json_value_to_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Parse + validate an API URL. Returns the lowercased host
/// (without any port) for allowlist checks. Strict on purpose:
/// only HTTPS, no userinfo, no whitespace/fragment, host
/// required; an explicit port must be digits-only. Error
/// messages NEVER echo the input, because it may contain an API
/// key.
pub fn parse_api_url(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("địa chỉ API đang trống".into());
    }
    if s.len() > 2048 {
        return Err("địa chỉ API quá dài".into());
    }
    if s.contains('#') || s.chars().any(|c| c.is_ascii_whitespace()) {
        return Err("địa chỉ API phải có dạng https://host/path".into());
    }
    // Byte-compare the scheme (see parse_webhook_url for why
    // slicing is avoided before the match).
    let prefix_ok = s.len() >= 8 && s.as_bytes()[..8].eq_ignore_ascii_case(b"https://");
    if !prefix_ok {
        return Err("địa chỉ API phải dùng https://".into());
    }
    let rest = &s[8..];
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err("địa chỉ API phải có dạng https://host/path".into());
    }
    // Split an explicit port (digits only); IPv6 literals are
    // rejected — bracketed hosts are out of scope for v1.
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err("cổng của địa chỉ API phải là số".into());
            }
            if p.parse::<u16>().is_err() {
                return Err("cổng của địa chỉ API ngoài khoảng cho phép".into());
            }
            (h, Some(p))
        }
        None => (authority, None),
    };
    let _ = port;
    if host.is_empty() || host.contains('[') || host.contains(']') {
        return Err("địa chỉ API phải có dạng https://host/path".into());
    }
    Ok(host.to_ascii_lowercase())
}

/// Whether `host` (lowercased) passes the allowlist. An empty
/// allowlist allows everything. Entries match exactly, or — when
/// an entry starts with `.` — as a suffix (`.example.com`
/// matches `api.example.com` but not `example.com` itself).
/// Entries are trimmed and lowercased before comparing.
pub fn host_allowed(host: &str, allowlist: &[String]) -> bool {
    if allowlist.is_empty() {
        return true;
    }
    let host = host.trim().to_ascii_lowercase();
    allowlist.iter().any(|entry| {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            return false;
        }
        if let Some(suffix) = entry.strip_prefix('.') {
            !suffix.is_empty() && host.ends_with(&format!(".{suffix}")) && host != suffix
        } else {
            host == entry
        }
    })
}

/// Build the API client for one hop: pinned to the validated IP
/// for `host` (T-PR3-02), proxies disabled (T-PR3-03), no
/// automatic redirects (PR-03 / B4-D02), and a per-hop timeout
/// taken from the fetch's remaining budget (T-PR3-04).
fn build_api_client(
    host: &str,
    pinned: SocketAddr,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(format!(
            "Nicord/{} (personal use)",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(timeout)
        // No proxy (T-PR3-03): a configured HTTP(S)_PROXY would
        // resolve/route the host independently of the fence.
        .no_proxy()
        // No automatic redirects (PR-03 / B4-D02): reqwest's
        // default policy would follow up to 10 redirects to any
        // host, bypassing the allowlist, the HTTPS-only rule,
        // and the public-IP check below.
        .redirect(reqwest::redirect::Policy::none())
        // Pin the connection to the validated IP (T-PR3-02):
        // reqwest must not resolve the hostname a second time
        // at connect, or a DNS change between the check and the
        // connect could bypass the fence. TLS SNI / certificate
        // verification still use the hostname, not the IP.
        .resolve(host, pinned)
        .build()
        .map_err(|e| format!("không tạo được HTTP client: {e}"))
}

/// Cap a rendered API value at `API_MAX_VALUE_CHARS` (T-PR3-05,
/// T-PR3-06): a longer value is cut to cap-1 characters plus an
/// ellipsis, so the result is exactly the cap — never over it —
/// and a value at or under the cap is returned unchanged.
pub fn cap_rendered_value(rendered: String) -> String {
    if rendered.chars().count() > API_MAX_VALUE_CHARS {
        let truncated: String = rendered
            .chars()
            .take(API_MAX_VALUE_CHARS.saturating_sub(1))
            .collect();
        format!("{truncated}…")
    } else {
        rendered
    }
}

/// Fetch one field from a JSON HTTPS endpoint. The URL is
/// validated (HTTPS + allowlist + public-IP resolve) before any
/// request, redirects are followed manually with the same checks
/// on every hop (PR-03 / B4-D02), the body is capped while
/// streaming, and no part of the URL or body ever appears in an
/// error message.
///
/// One overall deadline (T-PR3-04) covers DNS, every redirect
/// hop, and the body read: the per-request timeout alone used to
/// reset on each hop and exclude DNS, so a fetch could run far
/// past its advertised limit.
pub async fn fetch_api_value(
    url: &str,
    field_path: &str,
    timeout_secs: u64,
    max_bytes: usize,
    allowlist: &[String],
) -> Result<String, String> {
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(clamp_api_timeout(timeout_secs));
    match tokio::time::timeout_at(
        deadline,
        fetch_api_value_inner(url, field_path, max_bytes, allowlist, deadline),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err("API vượt quá thời gian cho phép".into()),
    }
}

async fn fetch_api_value_inner(
    url: &str,
    field_path: &str,
    max_bytes: usize,
    allowlist: &[String],
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    let mut current =
        reqwest::Url::parse(url.trim()).map_err(|_| "địa chỉ API không hợp lệ".to_string())?;
    let mut redirects = 0u32;
    loop {
        let host = parse_api_url(current.as_str())?;
        if !host_allowed(&host, allowlist) {
            return Err(format!(
                "host '{host}' không nằm trong danh sách host được phép"
            ));
        }
        // Resolve + validate, then pin the connection to the
        // first validated address (T-PR3-02): reqwest must not
        // resolve the hostname a second time at connect.
        let addrs = resolve_public_addrs(&host).await?;
        let port = current.port_or_known_default().unwrap_or(443);
        let pinned = SocketAddr::new(addrs[0], port);
        // Remaining budget for this hop (T-PR3-04).
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .unwrap_or(Duration::ZERO);
        if remaining.is_zero() {
            return Err("API vượt quá thời gian cho phép".into());
        }
        let client = build_api_client(&host, pinned, remaining)?;
        let resp = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| reqwest_error("lỗi mạng", e).to_string())?;
        let status = resp.status();
        if status.is_redirection() {
            if redirects >= 10 {
                return Err("API chuyển hướng quá 10 lần".into());
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "API chuyển hướng nhưng không có Location".to_string())?;
            let next = current
                .join(location)
                .map_err(|_| "URL chuyển hướng không hợp lệ".to_string())?;
            if next.scheme() != "https" {
                return Err("API chuyển hướng sang địa chỉ không dùng https".into());
            }
            current = next;
            redirects += 1;
            continue;
        }
        if !status.is_success() {
            return Err(format!("API trả về HTTP {status}"));
        }
        // Stream with a hard cap: a response over the cap is refused
        // as soon as it crosses it, without buffering the rest.
        let mut buf: Vec<u8> = Vec::new();
        let mut resp = resp;
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if buf.len() + chunk.len() > max_bytes {
                        return Err(format!(
                            "phản hồi API vượt giới hạn {}",
                            crate::scheduler::format_bytes(max_bytes as u64)
                        ));
                    }
                    buf.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => return Err(reqwest_error("lỗi mạng", e).to_string()),
            }
        }
        let doc: serde_json::Value = serde_json::from_slice(&buf)
            .map_err(|_| "phản hồi API không phải JSON hợp lệ".to_string())?;
        let value = extract_json_path(&doc, field_path)
            .ok_or_else(|| format!("không tìm thấy trường '{field_path}' trong phản hồi API"))?;
        let rendered = json_value_to_string(value);
        // Cap the extracted value (PR-03 / B4-D18): an empty path
        // over a 1 MiB document used to flow straight into a
        // template variable, far past Discord's 2000-char limit.
        return Ok(cap_rendered_value(rendered));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> serde_json::Value {
        serde_json::json!({
            "weather": { "temp": 21.5, "city": "Hanoi" },
            "items": [{ "name": "a" }, { "name": "b" }],
            "count": 3,
            "ok": true,
            "nothing": null,
            "nested": { "deep": { "list": [10, 20] } }
        })
    }

    #[test]
    fn json_path_extracts_nested_fields_and_indices() {
        let d = doc();
        assert_eq!(
            extract_json_path(&d, "weather.temp"),
            Some(&serde_json::json!(21.5))
        );
        assert_eq!(
            extract_json_path(&d, "items.1.name"),
            Some(&serde_json::json!("b"))
        );
        assert_eq!(
            extract_json_path(&d, "nested.deep.list.0"),
            Some(&serde_json::json!(10))
        );
        assert_eq!(extract_json_path(&d, ""), Some(&d));
        // Missing keys, bad indices, and malformed paths -> None.
        assert_eq!(extract_json_path(&d, "weather.nope"), None);
        assert_eq!(extract_json_path(&d, "items.5"), None);
        assert_eq!(extract_json_path(&d, "items.x"), None);
        assert_eq!(extract_json_path(&d, "count.0"), None);
        assert_eq!(extract_json_path(&d, "weather..temp"), None);
        assert_eq!(extract_json_path(&d, ".weather"), None);
        assert_eq!(extract_json_path(&d, "weather."), None);
        // A numeric segment never matches an object key.
        let obj = serde_json::json!({"0": "zero"});
        assert_eq!(extract_json_path(&obj, "0"), None);
    }

    #[test]
    fn json_values_render_as_template_text() {
        assert_eq!(json_value_to_string(&serde_json::json!("hi")), "hi");
        assert_eq!(json_value_to_string(&serde_json::json!(42)), "42");
        assert_eq!(json_value_to_string(&serde_json::json!(21.5)), "21.5");
        assert_eq!(json_value_to_string(&serde_json::json!(true)), "true");
        assert_eq!(json_value_to_string(&serde_json::Value::Null), "");
        assert_eq!(
            json_value_to_string(&serde_json::json!({"a": 1})),
            "{\"a\":1}"
        );
        assert_eq!(json_value_to_string(&serde_json::json!([1, 2])), "[1,2]");
    }

    #[test]
    fn api_url_parsing_is_strict_about_scheme_and_shape() {
        assert_eq!(
            parse_api_url("https://api.example.com/v1/weather?key=SECRET").unwrap(),
            "api.example.com"
        );
        assert_eq!(
            parse_api_url("HTTPS://API.Example.COM/x").unwrap(),
            "api.example.com"
        );
        assert_eq!(
            parse_api_url("https://localhost:8080/data").unwrap(),
            "localhost"
        );
        assert_eq!(
            parse_api_url("https://127.0.0.1/data").unwrap(),
            "127.0.0.1"
        );
        // Errors never echo the input (it may carry an API key).
        for bad in [
            "http://api.example.com/x",
            "https://user:pass@api.example.com/x",
            "https://api.example.com:abc/x",
            "https://api.example.com:99999/x",
            "https:///path",
            "https://api.example.com/x y",
            "https://api.example.com/x#frag",
            "https://[::1]/x",
            "",
            "not a url",
        ] {
            let err = parse_api_url(bad).unwrap_err();
            assert!(!err.contains("SECRET"), "error leaks input: {err}");
            assert!(!err.contains(bad) || bad.is_empty(), "error: {err}");
        }
    }

    #[test]
    fn allowlist_matching_covers_exact_suffix_and_empty() {
        let list = vec!["api.example.com".to_string(), ".trusted.org".to_string()];
        assert!(host_allowed("api.example.com", &list));
        assert!(host_allowed("API.EXAMPLE.COM", &list));
        assert!(host_allowed("data.trusted.org", &list));
        assert!(!host_allowed("trusted.org", &list));
        assert!(!host_allowed("eviltrusted.org", &list));
        assert!(!host_allowed("other.com", &list));
        assert!(host_allowed("anything.example", &[]));
        assert!(host_allowed(
            "x.com",
            &[String::new(), "  ".to_string(), "x.com".to_string()]
        ));
    }

    #[test]
    fn public_ip_check_rejects_special_addresses() {
        // PR-03 (B4-D01): loopback, private, link-local (incl.
        // cloud metadata 169.254.169.254), CGNAT, multicast,
        // documentation and reserved ranges are never public.
        // Follow-up T-PR3-01 adds the cases the first version
        // missed: the whole 0.0.0.0/8, 192.0.0.0/24 and the
        // other IANA /24s, site-local fec0::/10, IPv4-compatible
        // ::/96, Teredo, benchmarking, ORCHID, 6to4, discard-only
        // and NAT64 IPv6 ranges.
        for bad in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.5",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "0.1.2.3",
            "100.64.0.1",
            "224.0.0.1",
            "192.0.2.1",
            "192.0.0.1",
            "192.0.0.8",
            "192.0.0.9",
            "192.31.196.1",
            "192.52.193.1",
            "192.88.99.1",
            "192.175.48.1",
            "198.51.100.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fec0::1",
            "feff::1",
            "::127.0.0.1",
            "::10.0.0.1",
            "fc00::1",
            "fd12:3456::1",
            "2001:db8::1",
            "2001:2::1",
            "2001::1",
            "2001:10::1",
            "2002::1",
            "100::1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = bad.parse().unwrap();
            assert!(!is_public_ip(ip), "{bad} must not be public");
        }
        for good in [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = good.parse().unwrap();
            assert!(is_public_ip(ip), "{good} must be public");
        }
    }

    #[test]
    fn capped_rendered_value_is_exactly_the_cap() {
        // T-PR3-05/06: the cap is Discord's 2000-char limit and
        // truncation reserves one char for the ellipsis, so the
        // result is exactly the cap — never 4001, never 2001.
        assert_eq!(API_MAX_VALUE_CHARS, 2000);
        let at_cap = "x".repeat(API_MAX_VALUE_CHARS);
        assert_eq!(cap_rendered_value(at_cap.clone()), at_cap);
        let over = "y".repeat(API_MAX_VALUE_CHARS + 1);
        let capped = cap_rendered_value(over);
        assert_eq!(capped.chars().count(), API_MAX_VALUE_CHARS);
        assert!(capped.ends_with('…'));
        let long = "z".repeat(5000);
        let capped = cap_rendered_value(long);
        assert_eq!(capped.chars().count(), API_MAX_VALUE_CHARS);
        assert!(capped.ends_with('…'));
        // Multibyte chars count as chars, not bytes.
        let wide = "é".repeat(API_MAX_VALUE_CHARS + 1);
        let capped = cap_rendered_value(wide);
        assert_eq!(capped.chars().count(), API_MAX_VALUE_CHARS);
        assert!(capped.ends_with('…'));
    }

    #[tokio::test]
    async fn resolve_check_blocks_literal_private_ips_without_dns() {
        // PR-03 (B4-D01): literal IPs never touch DNS, so these
        // assertions run offline and deterministically.
        for bad in [
            "127.0.0.1",
            "169.254.169.254",
            "10.1.2.3",
            "192.0.0.1",
            "fec0::1",
        ] {
            assert!(
                resolve_public_addrs(bad).await.is_err(),
                "{bad} must be rejected"
            );
        }
        assert_eq!(
            resolve_public_addrs("8.8.8.8").await.unwrap(),
            vec!["8.8.8.8".parse::<IpAddr>().unwrap()]
        );
        // T-PR3-08: no `localhost` assertion here — whether it
        // resolves to loopback or (on some machines) to a public
        // address depends on the machine resolver, so the check
        // is not deterministic. Localhost blocking is covered by
        // the `is_public_ip("::1" / "127.0.0.1")` unit cases.
    }

    #[test]
    fn api_timeout_is_clamped_to_1_60_seconds() {
        // PR-03 (B4-D18): the old code only clamped the lower bound.
        assert_eq!(clamp_api_timeout(0), 1);
        assert_eq!(clamp_api_timeout(1), 1);
        assert_eq!(clamp_api_timeout(10), 10);
        assert_eq!(clamp_api_timeout(60), 60);
        assert_eq!(clamp_api_timeout(3600), 60);
    }
}
