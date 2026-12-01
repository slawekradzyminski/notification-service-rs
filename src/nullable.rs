//! Fields that may be missing **or `null`**. The backend is a Java/Jackson service and writes unset
//! fields as an explicit `null`; `#[serde(default)]` only covers a missing field, so lists use
//! `#[serde(default, deserialize_with = "nullable::list")]` (see `ollama-mock-rs`).

use serde::{Deserialize, Deserializer};

/// `null` becomes an empty list.
///
/// # Errors
///
/// Fails like `Vec<T>` for any other value of the wrong type.
pub fn list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Page {
        #[serde(default, deserialize_with = "super::list")]
        events: Vec<u32>,
    }

    #[test]
    fn null_and_missing_lists_are_empty() {
        for json in ["{}", r#"{"events":null}"#] {
            assert_eq!(
                serde_json::from_str::<Page>(json).unwrap().events,
                [] as [u32; 0]
            );
        }
        assert_eq!(
            serde_json::from_str::<Page>(r#"{"events":[1]}"#)
                .unwrap()
                .events,
            vec![1]
        );
    }

    #[test]
    fn values_of_the_wrong_type_still_fail() {
        for json in [
            r#"{"events":"x"}"#,
            r#"{"events":{}}"#,
            r#"{"events":[null]}"#,
        ] {
            assert!(serde_json::from_str::<Page>(json).is_err(), "{json}");
        }
        assert_eq!(
            serde_json::from_str::<Page>(r#"{"events":[]}"#)
                .unwrap()
                .events,
            [] as [u32; 0]
        );
    }
}
