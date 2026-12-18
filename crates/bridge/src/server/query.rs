//! Query strings of the read endpoints: `key=value` pairs joined by `&`.
//! Anything malformed, and any key the endpoint does not know, is a 400.

use std::str::FromStr;

use axum::http::StatusCode;
use percent_encoding::percent_decode_str;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

/// The `key=value` pairs of `query` (empty pairs skipped); a pair without
/// `=` is a 400.
pub(crate) fn pairs(query: Option<&str>) -> impl Iterator<Item = Result<(&str, &str), StatusCode>> {
    query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| pair.split_once('=').ok_or(StatusCode::BAD_REQUEST))
}

/// `value` parsed as a number, or a 400.
pub(super) fn number<T: FromStr>(value: &str) -> Result<T, StatusCode> {
    value.parse().map_err(|_| StatusCode::BAD_REQUEST)
}

/// `query` as a strict request type `T` (one that refuses unknown
/// fields): each key once, values percent-decoded (`+` is a space), the
/// keys in `numbers` as `u16`s and the rest as strings. Anything malformed,
/// repeated or unknown to `T` is a 400.
pub(crate) fn strict<T: DeserializeOwned>(
    query: Option<&str>,
    numbers: &[&str],
) -> Result<T, StatusCode> {
    let mut wire = Map::new();
    for pair in pairs(query) {
        let (key, value) = pair?;
        let value = percent_decode_str(&value.replace('+', " "))
            .decode_utf8()
            .map_err(|_| StatusCode::BAD_REQUEST)?
            .into_owned();
        let value = if numbers.contains(&key) {
            Value::from(number::<u16>(&value)?)
        } else {
            Value::String(value)
        };
        if wire.insert(key.to_owned(), value).is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    serde_json::from_value(Value::Object(wire)).map_err(|_| StatusCode::BAD_REQUEST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_split_on_ampersands_and_equals() {
        let got: Result<Vec<_>, _> = pairs(Some("a=1&&b=")).collect();
        assert_eq!(got, Ok(vec![("a", "1"), ("b", "")]));
        assert_eq!(pairs(None).count(), 0);
        assert!(pairs(Some("a")).any(|p| p.is_err()));
        assert_eq!(number::<u32>("7"), Ok(7));
        assert_eq!(number::<u32>("-1"), Err(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn find_queries_are_strict() {
        let parsed: protocol::FindQuery = strict(Some("q=flaky%20test+now"), &[]).expect("ok");
        assert_eq!(parsed.q.as_str(), "flaky test now");
        for bad in [
            None,
            Some("q="),
            Some("q=x&q=y"),
            Some("q=x&since=3"),
            Some("q=%FF"),
            Some("q=a%0Ab"),
            Some("q"),
        ] {
            assert_eq!(
                strict::<protocol::FindQuery>(bad, &[]).err(),
                Some(StatusCode::BAD_REQUEST),
                "{bad:?}"
            );
        }
    }
}
