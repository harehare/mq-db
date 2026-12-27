//! `ETag`, `If-Match` and `If-None-Match` for documents.

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};

/// The version of a document: a hash of its Markdown.
pub(crate) fn etag(hash: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{hash:016x}\"")).expect("hex digits are a valid header")
}

/// The entity tags of one header.
#[derive(Debug, PartialEq)]
enum Tags {
    Any,
    Listed(Vec<Tag>),
}

#[derive(Debug, PartialEq)]
struct Tag {
    weak: bool,
    opaque: String,
}

/// What must hold for a change to be made.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Preconditions {
    if_match: Option<Tags>,
    if_none_match: Option<Tags>,
}

impl Preconditions {
    pub(crate) fn of(headers: &HeaderMap) -> Result<Self, String> {
        Ok(Self {
            if_match: Tags::of(headers, header::IF_MATCH)?,
            if_none_match: Tags::of(headers, header::IF_NONE_MATCH)?,
        })
    }

    /// `current` is `None` without a document, and holds `None` if its hash is unknown.
    pub(crate) fn hold(&self, current: Option<Option<u64>>) -> bool {
        let matches = |tags: &Tags, weak_too: bool| match (tags, current) {
            (_, None) => false,
            (Tags::Any, Some(_)) => true,
            (Tags::Listed(_), Some(None)) => false,
            (Tags::Listed(tags), Some(Some(hash))) => {
                let hash = format!("{hash:016x}");
                tags.iter()
                    .any(|t| t.opaque == hash && (weak_too || !t.weak))
            }
        };

        self.if_match.as_ref().is_none_or(|t| matches(t, false))
            && !self
                .if_none_match
                .as_ref()
                .is_some_and(|t| matches(t, true))
    }
}

impl Tags {
    fn of(headers: &HeaderMap, name: HeaderName) -> Result<Option<Self>, String> {
        let malformed = || format!("malformed {name} header");
        let mut values = Vec::new();

        for value in headers.get_all(&name) {
            values.push(value.to_str().map_err(|_| malformed())?);
        }

        if values.is_empty() {
            return Ok(None);
        }

        Self::parse(&values.join(","))
            .map(Some)
            .ok_or_else(malformed)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut rest = text.trim();

        if rest == "*" {
            return Some(Self::Any);
        }

        let mut tags = Vec::new();

        loop {
            let (weak, quoted) = match rest.strip_prefix("W/") {
                Some(quoted) => (true, quoted),
                None => (false, rest),
            };
            let (opaque, after) = quoted.strip_prefix('"')?.split_once('"')?;
            tags.push(Tag {
                weak,
                opaque: opaque.into(),
            });
            rest = after.trim_start();

            if rest.is_empty() {
                return Some(Self::Listed(tags));
            }

            rest = rest.strip_prefix(',')?.trim_start();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const HASH: u64 = 0xab;
    const TAG: &str = "\"00000000000000ab\"";

    fn conditions(name: HeaderName, value: &str) -> Result<Preconditions, String> {
        let mut headers = HeaderMap::new();
        headers.insert(name, value.parse().unwrap());
        Preconditions::of(&headers)
    }

    #[test]
    fn the_tag_is_the_quoted_hash() {
        assert_eq!(etag(HASH), TAG);
    }

    #[rstest]
    #[case::same(TAG, Some(Some(HASH)), true)]
    #[case::changed(TAG, Some(Some(1)), false)]
    #[case::missing(TAG, None, false)]
    #[case::unknown_hash(TAG, Some(None), false)]
    #[case::one_of("\"x,y\" , \"00000000000000ab\"", Some(Some(HASH)), true)]
    #[case::weak("W/\"00000000000000ab\"", Some(Some(HASH)), false)]
    #[case::any("*", Some(None), true)]
    #[case::any_missing("*", None, false)]
    fn if_match(#[case] value: &str, #[case] current: Option<Option<u64>>, #[case] holds: bool) {
        let c = conditions(header::IF_MATCH, value).unwrap();
        assert_eq!(c.hold(current), holds);
    }

    #[rstest]
    #[case::same(TAG, Some(Some(HASH)), false)]
    #[case::weak("W/\"00000000000000ab\"", Some(Some(HASH)), false)]
    #[case::changed(TAG, Some(Some(1)), true)]
    #[case::any("*", Some(Some(HASH)), false)]
    #[case::any_missing("*", None, true)]
    fn if_none_match(
        #[case] value: &str,
        #[case] current: Option<Option<u64>>,
        #[case] holds: bool,
    ) {
        let c = conditions(header::IF_NONE_MATCH, value).unwrap();
        assert_eq!(c.hold(current), holds);
    }

    #[rstest]
    fn a_malformed_header_is_refused(
        #[values("", "ab", "\"ab", "\"a\" \"b\"", "\"a\",", "*, \"a\"")] value: &str,
    ) {
        assert!(conditions(header::IF_MATCH, value).is_err());
    }

    #[test]
    fn repeated_headers_are_one_list() {
        let mut headers = HeaderMap::new();
        headers.append(header::IF_MATCH, "\"x\"".parse().unwrap());
        headers.append(header::IF_MATCH, TAG.parse().unwrap());
        assert!(Preconditions::of(&headers).unwrap().hold(Some(Some(HASH))));
    }
}
