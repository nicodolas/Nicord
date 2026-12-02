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
//!   private address is caught at resolve time. Redirects are
//!   followed manually (max 10) and every hop is re-validated
//!   the same way. Residual TOCTOU: DNS could change between the
//!   resolve check and the connect; a connection-level pin is
//!   out of scope for v1 and is documented in the PR body.
//! - Per-fetch timeout (default 10 s, clamped to 1–60 s) and a
//!   1 MiB response cap enforced while streaming — a huge or
//!   hanging response can never stall the engine or exhaust
//!   memory. Extracted values are capped at 4000 characters.
//! - No credentials are ever attached (no auth headers, no
//!   cookies); the URL itself may carry an API key, so it is
//!   stored via the secret store, never logged, and never echoed
//!   in error messages — errors name the host at most.
//! - The response body is never logged or echoed: only the
//!   extracted field value reaches the template.

use crate::discord::reqwest_error;
use std::net::IpAddr;

/// Default per-fetch timeout in seconds.
pub const DEFAULT_API_TIMEOUT_SECS: u64 = 10;
/// Maximum response body accepted, in bytes (1 MiB).
pub const API_MAX_BYTES: usize = 1024 * 1024;
/// Maximum rendered value returned to a template, in characters
/// (PR-03 / B4-D18): an empty path returning a whole 1 MiB JSON
/// document used to flow straight into a template variable.
pub const API_MAX_VALUE_CHARS: usize = 4000;

/// Clamp a per-fetch timeout into the documented 1–60 s range
/// (PR-03 / B4-D18: the old code only clamped the lower bound).
pub fn clamp_api_timeout(timeout_secs: u64) -> u64 {
    timeout_secs.clamp(1, 60)
}

/// Whether an IP address is a public, globally-routable address
/// (PR-03 / B4-D01). Everything else — loopback, private
/// (RFC 1918), link-local, CGNAT (100.64/10), multicast,
/// broadcast, documentation, benchmarking, reserved, unique-local
/// and link-local IPv6, IPv4-mapped IPv6 of any of those — is
/// rejected for API fetches.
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
                || (o[0] == 100 && (64..=127).contains(&o[1])))
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let first = v.segments()[0];
            !(v.is_unspecified()
                || v.is_loopback()
                || v.is_multicast()
                || (0xfc00..0xfe00).contains(&first)
                || (0xfe80..0xfec0).contains(&first)
                || (first == 0x2001 && v.segments()[1] == 0x0db8))
        }
    }
}

/// Resolve `host` and check every resolved address is public
/// (PR-03 / B4-D01). Literal IPs are checked directly; hostnames
/// go through DNS. A name that does not resolve, or resolves to
/// no address, is an error — never a silent pass.
pub async fn host_resolves_to_public_ip(host: &str) -> Result<bool, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(is_public_ip(ip));
    }
    let addrs = tokio::net::lookup_host((host, 443))
        .await
        .map_err(|_| format!("không phân giải được host '{host}'"))?;
    let mut any = false;
    for addr in addrs {
        any = true;
        if !is_public_ip(addr.ip()) {
            return Ok(false);
        }
    }
    if !any {
        return Err(format!("host '{host}' không phân giải được địa chỉ nào"));
    }
    Ok(true)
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

/// Fetch one field from a JSON HTTPS endpoint. The URL is
/// validated (HTTPS + allowlist + public-IP resolve) before any
/// request, redirects are followed manually with the same checks
/// on every hop (PR-03 / B4-D02), the body is capped while
/// streaming, and no part of the URL or body ever appears in an
/// error message.
pub async fn fetch_api_value(
    url: &str,
    field_path: &str,
    timeout_secs: u64,
    max_bytes: usize,
    allowlist: &[String],
) -> Result<String, String> {
    let mut current =
        reqwest::Url::parse(url.trim()).map_err(|_| "địa chỉ API không hợp lệ".to_string())?;
    let client = reqwest::Client::builder()
        .user_agent(format!(
            "Nicord/{} (personal use)",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(std::time::Duration::from_secs(clamp_api_timeout(
            timeout_secs,
        )))
        // No automatic redirects (PR-03 / B4-D02): reqwest's
        // default policy would follow up to 10 redirects to any
        // host, bypassing the allowlist, the HTTPS-only rule,
        // and the public-IP check below.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("không tạo được HTTP client: {e}"))?;
    let mut redirects = 0u32;
    loop {
        let host = parse_api_url(current.as_str())?;
        if !host_allowed(&host, allowlist) {
            return Err(format!(
                "host '{host}' không nằm trong danh sách host được phép"
            ));
        }
        if !host_resolves_to_public_ip(&host).await? {
            return Err(format!(
                "host '{host}' phân giải về địa chỉ IP nội bộ — bị chặn để chống SSRF"
            ));
        }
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
        if rendered.chars().count() > API_MAX_VALUE_CHARS {
            let truncated: String = rendered.chars().take(API_MAX_VALUE_CHARS).collect();
            return Ok(format!("{truncated}…"));
        }
        return Ok(rendered);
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
        for bad in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.5",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "224.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "2001:db8::1",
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
        ] {
            let ip: IpAddr = good.parse().unwrap();
            assert!(is_public_ip(ip), "{good} must be public");
        }
    }

    #[tokio::test]
    async fn resolve_check_blocks_literal_private_ips_without_dns() {
        // PR-03 (B4-D01): literal IPs never touch DNS, so these
        // assertions run offline and deterministically.
        assert!(!host_resolves_to_public_ip("127.0.0.1").await.unwrap());
        assert!(!host_resolves_to_public_ip("169.254.169.254").await.unwrap());
        assert!(!host_resolves_to_public_ip("10.1.2.3").await.unwrap());
        assert!(host_resolves_to_public_ip("8.8.8.8").await.unwrap());
        // `localhost` must never resolve to a public address: it
        // either resolves to loopback (blocked) or DNS fails in
        // the sandbox (also not a pass).
        if let Ok(public) = host_resolves_to_public_ip("localhost").await {
            assert!(!public, "localhost must not be public");
        }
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
