//! Sanitization and normalization for public runtime and bootstrap metadata.
//!
//! Every helper here uses a strict allowlist so untrusted or misconfigured
//! environment variables can never echo credentials, DSNs, file paths, or
//! control characters on unauthenticated endpoints (`/api/runtime`,
//! `/api/web/bootstrap`).

/// Maximum accepted byte length for a public origin URL (`installer_origin`).
pub const MAX_ORIGIN_LEN: usize = 256;

/// Maximum accepted byte length for a `deployed_at` timestamp string.
pub const MAX_DEPLOYED_AT_LEN: usize = 35;

/// Validates and normalizes a git commit SHA (7..=40 ASCII hex digits, lowercased).
pub fn sanitize_build_commit(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !(7..=40).contains(&trimmed.len()) || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn parse_ascii_u16(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<u16>().ok()
}

fn valid_calendar_clock(year: u16, month: u16, day: u16, hour: u16, min: u16, sec: u16) -> bool {
    (1970..=9999).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour <= 23
        && min <= 59
        && sec <= 60
}

/// Validates and normalizes a deployment timestamp.
///
/// Accepts either:
/// - Compact UTC timestamps produced by `deploy/proofmesh-host-deploy.sh`
///   (`YYYYMMDDTHHMMSSZ`), normalized to RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`), or
/// - RFC 3339 timestamps (`YYYY-MM-DDTHH:MM:SS[.fffffffff](Z|±HH:MM)`),
///   capped at [`MAX_DEPLOYED_AT_LEN`] bytes.
pub fn sanitize_deployed_at(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DEPLOYED_AT_LEN || !trimmed.is_ascii() {
        return None;
    }
    let bytes = trimmed.as_bytes();

    // Compact UTC format: YYYYMMDDTHHMMSSZ (16 bytes).
    if bytes.len() == 16 && matches!(bytes[8], b'T' | b't') && matches!(bytes[15], b'Z' | b'z') {
        let year = parse_ascii_u16(&bytes[0..4])?;
        let month = parse_ascii_u16(&bytes[4..6])?;
        let day = parse_ascii_u16(&bytes[6..8])?;
        let hour = parse_ascii_u16(&bytes[9..11])?;
        let min = parse_ascii_u16(&bytes[11..13])?;
        let sec = parse_ascii_u16(&bytes[13..15])?;
        if !valid_calendar_clock(year, month, day, hour, min, sec) {
            return None;
        }
        return Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z"
        ));
    }

    // RFC 3339 format: YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM).
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_ascii_u16(&bytes[0..4])?;
    let month = parse_ascii_u16(&bytes[5..7])?;
    let day = parse_ascii_u16(&bytes[8..10])?;
    let hour = parse_ascii_u16(&bytes[11..13])?;
    let min = parse_ascii_u16(&bytes[14..16])?;
    let sec = parse_ascii_u16(&bytes[17..19])?;
    if !valid_calendar_clock(year, month, day, hour, min, sec) {
        return None;
    }

    let mut rest = &bytes[19..];
    let mut frac = "";
    if rest.first() == Some(&b'.') {
        let mut digits = 0usize;
        while digits < rest.len() - 1 && rest[1 + digits].is_ascii_digit() {
            digits += 1;
        }
        if !(1..=9).contains(&digits) {
            return None;
        }
        frac = std::str::from_utf8(&rest[..=digits]).ok()?;
        rest = &rest[1 + digits..];
    }

    let tz = if rest.len() == 1 && matches!(rest[0], b'Z' | b'z') {
        "Z".to_string()
    } else if rest.len() == 6 && matches!(rest[0], b'+' | b'-') && rest[3] == b':' {
        let tz_hour = parse_ascii_u16(&rest[1..3])?;
        let tz_min = parse_ascii_u16(&rest[4..6])?;
        if tz_hour > 23 || tz_min > 59 {
            return None;
        }
        let sign = rest[0] as char;
        format!("{sign}{tz_hour:02}:{tz_min:02}")
    } else {
        return None;
    };

    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}{frac}{tz}"
    ))
}

fn is_authority_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
}

fn is_host_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

/// Validates and normalizes an `http://` or `https://` origin string for public
/// bootstrap metadata (`installer_origin`).
///
/// Rejects paths, query strings, fragments, userinfo (`user:pass@`), non-HTTP
/// schemes, control characters, whitespace, and oversized strings.
pub fn sanitize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > MAX_ORIGIN_LEN || !trimmed.is_ascii() {
        return None;
    }
    let (scheme, authority) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http://", rest)
    } else {
        return None;
    };
    if authority.is_empty() || !authority.bytes().all(is_authority_byte) {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        if addr.is_empty() || !addr.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return None;
        }
        if !tail.is_empty() {
            let port_str = tail.strip_prefix(':')?;
            let port: u16 = port_str.parse().ok()?;
            if port == 0 {
                return None;
            }
        }
    } else {
        if authority.contains('[') || authority.contains(']') {
            return None;
        }
        let (host, port_opt) = match authority.split_once(':') {
            Some((host, port_str)) => (host, Some(port_str)),
            None => (authority, None),
        };
        if host.is_empty()
            || host.starts_with('.')
            || host.ends_with('.')
            || host.starts_with('-')
            || host.ends_with('-')
            || host.contains("..")
            || !host.bytes().all(is_host_byte)
        {
            return None;
        }
        if let Some(port_str) = port_opt {
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let port: u16 = port_str.parse().ok()?;
            if port == 0 {
                return None;
            }
        }
    }
    Some(format!("{scheme}{authority}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_build_commit_normalizes_valid_hex_and_rejects_secrets() {
        let full = "AE3E4BF61234567890ABCDEF1234567890ABCDEF";
        assert_eq!(
            sanitize_build_commit(&format!("  {full}\n")),
            Some(full.to_ascii_lowercase())
        );
        assert_eq!(sanitize_build_commit("ae3e4bf"), Some("ae3e4bf".into()));

        for bad in [
            "",
            "abc123",
            &"a".repeat(41),
            "ae3e4bf-dirty",
            "pm_secret_token_12345",
            "postgresql://user:pass@db/proofmesh",
            "ae3e4bf\r\nX-Injected: 1",
            "ghp_1234567890abcdef",
        ] {
            assert_eq!(sanitize_build_commit(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn sanitize_deployed_at_normalizes_compact_and_rfc3339_and_rejects_junk() {
        assert_eq!(
            sanitize_deployed_at("20261220T082735Z"),
            Some("2026-12-20T08:27:35Z".into())
        );
        assert_eq!(
            sanitize_deployed_at(" 2026-12-20t08:27:35z "),
            Some("2026-12-20T08:27:35Z".into())
        );
        assert_eq!(
            sanitize_deployed_at("2026-12-20T08:27:35.123456Z"),
            Some("2026-12-20T08:27:35.123456Z".into())
        );
        assert_eq!(
            sanitize_deployed_at("2026-12-20T08:27:35+08:00"),
            Some("2026-12-20T08:27:35+08:00".into())
        );

        for bad in [
            "",
            "2026-13-20T08:27:35Z",
            "2026-12-20T24:00:00Z",
            "2026-12-20T08:27:35.1234567890Z",
            "2026-12-20 08:27:35Z",
            "2026-12-20T08:27:35Z extra",
            "postgres://user:secret@host/db",
            "/opt/proofmesh/bin/pm-host",
            "Bearer pm_secret",
        ] {
            assert_eq!(sanitize_deployed_at(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn sanitize_origin_allows_clean_http_origins_and_rejects_credentials_and_paths() {
        assert_eq!(
            sanitize_origin("  https://proofmesh.dwknowledge.cloud/  "),
            Some("https://proofmesh.dwknowledge.cloud".into())
        );
        assert_eq!(
            sanitize_origin("http://127.0.0.1:8788"),
            Some("http://127.0.0.1:8788".into())
        );
        assert_eq!(
            sanitize_origin("http://[::1]:8788/"),
            Some("http://[::1]:8788".into())
        );

        let oversized = format!("https://{}.example", "a".repeat(260));
        for bad in [
            "",
            "javascript:alert(1)",
            "ftp://files.example",
            "https://user:pass@proofmesh.example",
            "https://proofmesh.example/path",
            "https://proofmesh.example?token=pm_secret",
            "https://proofmesh.example#frag",
            "https://proofmesh.example:0",
            "https://proofmesh.example:99999",
            "https://",
            "https://bad host",
            &oversized,
        ] {
            assert_eq!(sanitize_origin(bad), None, "must reject {bad:?}");
        }
    }
}
