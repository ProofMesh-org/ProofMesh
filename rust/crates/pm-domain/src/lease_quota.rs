//! Experimental member capacity (#1352). One setting and one CAS generation.
use crate::DomainError;
use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

pub const ACTIVE_LEASE_QUOTA: &str = "active_lease_quota";
const MAX_SLOTS: i64 = 1_000_000;
const SCALE: u64 = 1_000_000;

/// The wire value is a decimal number. Never multiply IEEE-754 approximations
/// when flooring a capacity (e.g. 0.29 * 100 can be 28.999999999999996).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveLeaseQuota {
    #[serde(
        rename = "coefficient",
        deserialize_with = "read_coefficient",
        serialize_with = "write_coefficient"
    )]
    millionths: u64,
    #[serde(deserialize_with = "read_slots")]
    base: i64,
    #[serde(deserialize_with = "read_slots")]
    cap: i64,
}

impl Default for ActiveLeaseQuota {
    fn default() -> Self {
        Self {
            millionths: 0,
            base: 4,
            cap: 20,
        }
    }
}

impl ActiveLeaseQuota {
    /// Draft precedence: retain the existing member limit until an administrator
    /// saves a complete replacement. Reset restores this startup value.
    pub fn startup(base: i64) -> Result<Self, DomainError> {
        if !(1..=MAX_SLOTS).contains(&base) {
            return Err(DomainError::BadRequest(format!(
                "experimental member quota requires a startup limit in 1..={MAX_SLOTS}"
            )));
        }
        Ok(Self {
            base,
            cap: base.max(Self::default().cap),
            ..Self::default()
        })
    }

    pub fn requires_score(self) -> bool {
        self.millionths != 0 && self.base < self.cap
    }

    pub fn lease_limit(self, score_cents: u64) -> i64 {
        let bonus =
            u128::from(score_cents) * u128::from(self.millionths) / (100 * u128::from(SCALE));
        (self.cap as u128).min(self.base as u128 + bonus) as i64
    }
}

fn read_slots<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    let slots = i64::deserialize(d)?;
    if !(1..=MAX_SLOTS).contains(&slots) {
        return Err(D::Error::custom(format!("expected 1..={MAX_SLOTS} slots")));
    }
    Ok(slots)
}

fn read_coefficient<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let number = serde_json::Number::deserialize(d)?;
    let raw = number.as_str();
    let invalid = || D::Error::custom("coefficient must be 0..=1000000 with up to 6 decimals");
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if fraction.len() > 6 {
        return Err(invalid());
    }
    let whole: u64 = whole.parse().map_err(|_| invalid())?;
    if whole > SCALE {
        return Err(invalid());
    }
    let digits = format!("{fraction:0<6}")
        .parse::<u64>()
        .map_err(|_| invalid())?;
    if whole == SCALE && digits != 0 {
        return Err(invalid());
    }
    Ok(whole * SCALE + digits)
}

fn write_coefficient<S: Serializer>(value: &u64, s: S) -> Result<S::Ok, S::Error> {
    let decimal = format!("{}.{:06}", value / SCALE, value % SCALE);
    decimal
        .trim_end_matches('0')
        .trim_end_matches('.')
        .parse::<serde_json::Number>()
        .map_err(serde::ser::Error::custom)?
        .serialize(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn lease_quota_examples_and_exact_floor() {
        let default = ActiveLeaseQuota::default();
        assert_eq!(default.lease_limit(0), 4);
        assert_eq!(default.lease_limit(u64::MAX), 4);
        assert!(!default.requires_score());
        for (score, coefficient, base, cap, expected) in [
            (10_000, 0.02, 4, 20, 6),
            (10_000, 0.02, 6, 20, 8),
            (80_000, 0.02, 4, 20, 20),
            (100_000, 0.02, 4, 20, 20),
            (100_000, 0.02, 4, 30, 24),
            (10_000, 0.29, 4, 50, 33),
            (9_999, 0.02, 4, 20, 5),
            (1_555, 2., 4, 50, 35),
            (0, 0.0, 7, 3, 3),
            (u64::MAX, 1_000_000.0, 1, 1_000_000, 1_000_000),
        ] {
            let quota: ActiveLeaseQuota =
                from_value(json!({"coefficient":coefficient,"base":base,"cap":cap})).unwrap();
            assert_eq!(quota.lease_limit(score), expected);
            assert_eq!(
                serde_json::from_str::<ActiveLeaseQuota>(&serde_json::to_string(&quota).unwrap())
                    .unwrap(),
                quota
            );
        }
        let smallest: ActiveLeaseQuota =
            serde_json::from_str(r#"{"coefficient":0.000001,"base":4,"cap":20}"#).unwrap();
        assert_eq!(smallest.lease_limit(100_000_000), 5);
        assert_eq!(
            serde_json::to_string(&smallest).unwrap(),
            r#"{"coefficient":0.000001,"base":4,"cap":20}"#
        );
        assert_eq!(ActiveLeaseQuota::startup(25).unwrap().lease_limit(0), 25);
        assert!(ActiveLeaseQuota::startup(0).is_err());
        assert!(ActiveLeaseQuota::startup(1_000_001).is_err());
    }

    #[test]
    fn lease_quota_is_a_closed_bounded_object() {
        for bad in [
            json!({"base":4,"cap":20}),
            json!({"coefficient":0,"base":4,"cap":20,"score":100}),
            json!({"coefficient":-1,"base":4,"cap":20}),
            json!({"coefficient":1000001,"base":4,"cap":20}),
            json!({"coefficient":0.1234567,"base":4,"cap":20}),
            json!({"coefficient":"0.02","base":4,"cap":20}),
            json!({"coefficient":0,"base":4.5,"cap":20}),
            json!({"coefficient":0,"base":0,"cap":20}),
            json!({"coefficient":0,"base":4,"cap":-1}),
            json!({"coefficient":0,"base":4,"cap":1000001}),
        ] {
            assert!(from_value::<ActiveLeaseQuota>(bad).is_err());
        }
        for bad in ["0.0000001", "1.0000000", "1000000.000001", "1e-7"] {
            let raw = format!(r#"{{"coefficient":{bad},"base":4,"cap":20}}"#);
            assert!(serde_json::from_str::<ActiveLeaseQuota>(&raw).is_err());
        }
    }
}
