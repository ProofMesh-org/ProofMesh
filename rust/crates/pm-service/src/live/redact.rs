use serde_json::Value;

pub(crate) fn scrub(text: &str, secrets: &[String]) -> String {
    let mut rest = text;
    let mut out = String::new();
    while !rest.is_empty() {
        let matched = secrets
            .iter()
            .find(|key| rest.starts_with(key.as_str()))
            .map(String::len)
            .or_else(|| {
                [
                    "pmi_",
                    "pm_device_",
                    "pm_dev_",
                    "pm_setup_",
                    "pm_recovery_",
                    "pm_web_",
                    "pm_inst_",
                    "pm_agent_",
                    "pmt_",
                    "pmx_",
                    "pm_",
                ]
                .iter()
                .find_map(|prefix| {
                    let len = if *prefix == "pmi_" { 24 } else { 43 };
                    let suffix = rest.strip_prefix(prefix)?.as_bytes().get(..len)?;
                    suffix
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                        .then_some(prefix.len() + len)
                })
            });
        if let Some(len) = matched {
            out.push_str("[redacted]");
            rest = &rest[len..]
        } else {
            let c = rest.chars().next().expect("nonempty remainder");
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}
pub(super) fn redact(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(s) => *s = scrub(s, secrets),
        Value::Array(a) => a.iter_mut().for_each(|v| redact(v, secrets)),
        Value::Object(o) => o.values_mut().for_each(|v| redact(v, secrets)),
        _ => (),
    }
}

// Decimal formatting rounds the original binary float, matching Python round(x, n).
pub(super) fn decimal_round(value: f64, places: usize) -> f64 {
    format!("{value:.places$}")
        .parse()
        .expect("formatted float")
}
