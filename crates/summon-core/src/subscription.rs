//! 只用来源的发生时间决定事件归属，接收时间用于判断何时交付超时。
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observation {
    Pending,
    Occurred(i64),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Matched,
    Late,
    TimedOut,
    Unverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub outcome: Outcome,
    pub occurred_ms: Option<i64>,
    pub decided_ms: i64,
}

pub fn decide(
    created_ms: i64,
    deadline_ms: i64,
    started_ms: i64,
    now_ms: i64,
    observation: Observation,
) -> Option<Decision> {
    let occurred_ms = match observation {
        Observation::Occurred(at) if (created_ms..=now_ms).contains(&at) => Some(at),
        _ => None,
    };
    let outcome = match occurred_ms {
        Some(at) if at <= deadline_ms => Outcome::Matched,
        Some(_) => Outcome::Late,
        // 到期前发出的查询可能拿到截止前的快照。跨过截止时须立即再查。
        None if started_ms < deadline_ms || now_ms < deadline_ms => return None,
        None if observation == Observation::Pending => Outcome::TimedOut,
        None => Outcome::Unverified,
    };
    Some(Decision {
        outcome,
        occurred_ms,
        decided_ms: now_ms,
    })
}

pub fn timeout_ms(raw: &str) -> Option<i64> {
    let scale = match raw.as_bytes().last()? {
        b's' => 1_000,
        b'm' => 60_000,
        b'h' => 3_600_000,
        b'd' => 86_400_000,
        _ => return None,
    };
    let n = &raw[..raw.len() - 1];
    if !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse::<i64>()
        .ok()?
        .checked_mul(scale)
        .filter(|ms| *ms > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Observation::*;
    use Outcome::*;
    #[test]
    fn subscription_deadline_is_inclusive_after_downtime() {
        for (obs, want) in [
            (Occurred(10), Matched),
            (Occurred(20), Matched),
            (Occurred(21), Late),
            (Pending, TimedOut),
            (Occurred(9), Unverified),
            (Occurred(101), Unverified),
            (Unknown, Unverified),
        ] {
            assert_eq!(decide(10, 20, 99, 100, obs).unwrap().outcome, want);
        }
        assert_eq!(decide(10, 20, 20, 20, Pending).unwrap().outcome, TimedOut);
    }
    #[test]
    fn subscription_needs_a_post_deadline_check() {
        for obs in [Pending, Unknown, Occurred(1)] {
            assert!(decide(10, 20, 12, 14, obs).is_none());
            assert!(decide(10, 20, 19, 25, obs).is_none());
        }
        assert_eq!(
            decide(10, 20, 19, 22, Occurred(20)).unwrap().outcome,
            Matched
        );
    }
    #[test]
    fn subscription_timeout_must_be_finite_and_positive() {
        for value in [
            "",
            "s",
            "0h",
            "15",
            "-2s",
            "1w",
            "1.5h",
            "9999999999999999999d",
            "٣h",
        ] {
            assert_eq!(timeout_ms(value), None);
        }
        for value in ["1d", "24h", "1440m", "86400s"] {
            assert_eq!(timeout_ms(value), Some(86400000))
        }
    }
}
