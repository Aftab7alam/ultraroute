use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::Url;

/// Validates an outbound upstream URL against SSRF targets.
/// When `allow_private` is true (used ONLY for explicit local mock testing or
/// trusted self-hosted installs via ALLOW_PRIVATE_UPSTREAMS=true), loopback and
/// private addresses are allowed while non-http(s) schemes remain blocked.
pub fn validate_external_url(raw: &str, allow_private: bool) -> Result<Url, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| "Invalid URL".to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err("Only http and https URLs are allowed".to_string()),
    }
    if parsed.host_str().is_none() {
        return Err("URL must include a hostname".to_string());
    }
    if allow_private {
        return Ok(parsed);
    }

    match parsed.host() {
        Some(url::Host::Ipv4(v4)) => {
            if is_blocked_ipv4(v4) {
                return Err("Blocked private, loopback, or link-local IP address".to_string());
            }
        }
        Some(url::Host::Ipv6(v6)) => {
            if is_blocked_ip(IpAddr::V6(v6)) {
                return Err("Blocked private, loopback, or link-local IP address".to_string());
            }
        }
        Some(url::Host::Domain(domain)) => {
            let host = domain.trim().trim_end_matches('.').to_lowercase();
            if host == "localhost"
                || host.ends_with(".localhost")
                || host.ends_with(".local")
                || host.ends_with(".internal")
                || host == "metadata.google.internal"
            {
                return Err("Blocked private or local hostname".to_string());
            }
            if let Ok(ip) = host.parse::<IpAddr>() {
                if is_blocked_ip(ip) {
                    return Err("Blocked private, loopback, or link-local IP address".to_string());
                }
            }
        }
        None => return Err("URL must include a hostname".to_string()),
    }

    Ok(parsed)
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT 100.64.0.0/10
        || (o[0] == 169 && o[1] == 254) // cloud metadata
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ipv4(mapped);
            }
            if let Some(compat) = ipv6_to_ipv4_compatible(v6) {
                return is_blocked_ipv4(compat);
            }
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // link-local fe80::/10
        }
    }
}

fn ipv6_to_ipv4_compatible(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = v6.segments();
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        let b = v6.octets();
        let v4 = Ipv4Addr::new(b[12], b[13], b[14], b[15]);
        if !v4.is_unspecified() && v4 != Ipv4Addr::new(0, 0, 0, 1) {
            return Some(v4);
        }
    }
    None
}

fn is_sensitive_connection_key(key: &str) -> bool {
    let lower: String = key
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect();
    if matches!(
        lower.as_str(),
        "apikey"
            | "apikeys"
            | "xapikey"
            | "authorization"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "cookie"
            | "cookies"
            | "password"
            | "passwd"
            | "clientsecret"
            | "privatekey"
            | "privkey"
            | "secretkey"
            | "seckey"
            | "accesskeysecret"
            | "sessiontoken"
            | "sessionkey"
            | "authtoken"
            | "signingsecret"
            | "signingkey"
            | "encryptionkey"
            | "masterkey"
            | "hmackey"
            | "webhooksecret"
            | "secret"
            | "token"
            | "bearertoken"
            | "globalapikey"
            | "apitoken"
            | "csrftoken"
            | "xsrftoken"
            | "oauthtoken"
            | "oauthsecret"
            | "oidcclientsecret"
            | "serviceaccount"
            | "serviceaccountjson"
            | "credentials"
            | "credential"
    ) {
        return true;
    }
    if lower.ends_with("secret")
        || lower.ends_with("password")
        || lower.ends_with("passwd")
        || lower.ends_with("apikey")
        || lower.ends_with("privatekey")
        || lower.ends_with("secretkey")
        || lower.ends_with("cookie")
        || lower.ends_with("cookies")
        || lower.ends_with("credential")
        || lower.ends_with("credentials")
    {
        return true;
    }
    if lower.ends_with("token")
        && !matches!(
            lower.as_str(),
            "maxtoken" | "mintoken" | "budgettoken" | "limittoken"
        )
    {
        return true;
    }
    false
}

fn strip_sensitive_recursive(val: serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let mut clean = serde_json::Map::new();
            for (k, v) in map {
                if is_sensitive_connection_key(&k) {
                    continue;
                }
                clean.insert(k, strip_sensitive_recursive(v));
            }
            serde_json::Value::Object(clean)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(strip_sensitive_recursive).collect())
        }
        other => other,
    }
}

/// Strip sensitive fields (top-level and nested, including providerSpecificData secrets)
/// from a provider connection JSON object before returning it.
pub fn sanitize_connection_json(obj: serde_json::Value) -> serde_json::Value {
    strip_sensitive_recursive(obj)
}

/// Strip sensitive fields from a settings JSON object before returning it.
pub fn sanitize_settings_json(obj: &serde_json::Value) -> (serde_json::Value, bool, bool) {
    let has_password = obj
        .get("password")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let oidc_secret = obj
        .get("oidcClientSecret")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let oidc_issuer = obj
        .get("oidcIssuerUrl")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let oidc_client = obj
        .get("oidcClientId")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    let mut safe = obj.clone();
    if let Some(map) = safe.as_object_mut() {
        map.remove("password");
        map.remove("oidcClientSecret");
        map.insert(
            "oidcConfigured".to_string(),
            serde_json::Value::Bool(oidc_issuer && oidc_client && oidc_secret),
        );
    }
    (safe, has_password, oidc_issuer && oidc_client && oidc_secret)
}

/// Redact credential-shaped tokens from error strings returned to clients or logs.
pub fn redact_secrets(input: &str) -> String {
    let mut out = input.to_string();
    for prefix in ["sk-", "pk-", "ghp_", "gho_", "AIza", "xoxb-", "Bearer "] {
        if let Some(idx) = out.find(prefix) {
            let start = idx + prefix.len();
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
                .map(|rel| start + rel)
                .unwrap_or(out.len());
            if end > start {
                out.replace_range(start..end, "[REDACTED]");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_loopback_and_ipv4_mapped_v6() {
        assert!(validate_external_url("http://127.0.0.1:8080/v1", false).is_err());
        assert!(validate_external_url("http://localhost:3000", false).is_err());
        assert!(validate_external_url("http://[::1]:3000", false).is_err());
        assert!(validate_external_url("http://[::ffff:127.0.0.1]:3000", false).is_err());
        assert!(validate_external_url("http://169.254.169.254/latest/meta-data", false).is_err());
        assert!(validate_external_url("http://10.0.0.5/api", false).is_err());
        assert!(validate_external_url("file:///etc/passwd", false).is_err());
        assert!(validate_external_url("https://api.openai.com/v1", false).is_ok());
    }

    #[test]
    fn allows_private_only_when_opted_in() {
        assert!(validate_external_url("http://127.0.0.1:9999/v1", true).is_ok());
        assert!(validate_external_url("file:///etc/passwd", true).is_err());
    }

    #[test]
    fn redacts_tokens() {
        let s = redact_secrets("Upstream failed with sk-abc1234567890xyz");
        assert!(!s.contains("abc1234567890xyz"));
        assert!(s.contains("[REDACTED]"));
    }

    #[test]
    fn sanitizes_top_level_and_nested_connection_secrets() {
        let input = serde_json::json!({
            "id": "c1",
            "provider": "codex",
            "apiKey": "sk-top-secret",
            "accessToken": "at-secret",
            "refreshToken": "rt-secret",
            "idToken": "id-secret",
            "providerSpecificData": {
                "baseUrl": "https://example.com/v1",
                "chatgptAccountId": "acct-123",
                "idToken": "nested-jwt-secret",
                "clientSecret": "nested-client-secret",
                "nestedToken": "nested-custom-token",
                "authCookie": "nested-cookie-secret",
                "maxTokens": 4096,
                "tokenType": "Bearer",
                "tokenExpiresAt": "2027-01-01T00:00:00Z",
                "nested": {
                    "refresh_token": "deep-rt-secret",
                    "custom-secret": "deep-custom-secret",
                    "displayLabel": "keep-me"
                }
            }
        });
        let safe = sanitize_connection_json(input);
        let serialized = safe.to_string();
        for leaked in [
            "sk-top-secret",
            "at-secret",
            "rt-secret",
            "id-secret",
            "nested-jwt-secret",
            "nested-client-secret",
            "nested-custom-token",
            "nested-cookie-secret",
            "deep-rt-secret",
            "deep-custom-secret",
        ] {
            assert!(!serialized.contains(leaked), "leaked secret: {leaked}");
        }
        assert_eq!(safe["providerSpecificData"]["baseUrl"], "https://example.com/v1");
        assert_eq!(safe["providerSpecificData"]["chatgptAccountId"], "acct-123");
        assert_eq!(safe["providerSpecificData"]["maxTokens"], 4096);
        assert_eq!(safe["providerSpecificData"]["tokenType"], "Bearer");
        assert_eq!(safe["providerSpecificData"]["tokenExpiresAt"], "2027-01-01T00:00:00Z");
        assert_eq!(safe["providerSpecificData"]["nested"]["displayLabel"], "keep-me");
    }
}
