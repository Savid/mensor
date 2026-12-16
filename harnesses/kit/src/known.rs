//! Where a fact came from: on screen now, observed earlier, said by the caller, or not known.

use serde::{Deserialize, Serialize};

/// A fact with its source. `at` is the harness's own clock: a turn, or milliseconds since the session began.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum Known<T> {
    /// Observed by the action that answers.
    Seen {
        /// The fact.
        value: T,
        /// When it was observed.
        at: u64,
    },
    /// Observed by an earlier action, and not since.
    Remembered {
        /// The fact.
        value: T,
        /// When it was last observed.
        at: u64,
    },
    /// Said by the caller, not observed.
    Told {
        /// The fact.
        value: T,
        /// When the caller said it.
        at: u64,
    },
    /// Not known.
    #[default]
    Unknown,
}

impl<T> Known<T> {
    /// The value, unless it is unknown.
    pub fn value(&self) -> Option<&T> {
        match self {
            Known::Seen { value, .. }
            | Known::Remembered { value, .. }
            | Known::Told { value, .. } => Some(value),
            Known::Unknown => None,
        }
    }

    /// The same fact once a new action begins: what was seen is now remembered.
    #[must_use]
    pub fn aged(self) -> Known<T> {
        match self {
            Known::Seen { value, at } => Known::Remembered { value, at },
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn sources_serialize_as_a_tag() {
        let seen = Known::Seen {
            value: "/tmp",
            at: 7,
        };
        assert_eq!(
            serde_json::to_value(&seen).unwrap(),
            json!({"source": "seen", "value": "/tmp", "at": 7})
        );
        assert_eq!(
            serde_json::to_value(Known::<u8>::Unknown).unwrap(),
            json!({"source": "unknown"})
        );
        let aged = seen.aged();
        assert_eq!(
            aged,
            Known::Remembered {
                value: "/tmp",
                at: 7
            }
        );
        assert_eq!(aged.value(), Some(&"/tmp"));
        assert_eq!(
            Known::Told { value: 1, at: 0 }.aged(),
            Known::Told { value: 1, at: 0 }
        );
    }
}
