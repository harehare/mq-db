//! `ETag`, `If-Match` and `If-None-Match` for documents.

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use mq_db::DocumentId;

/// The version of a document: its id, which a new document at the same path does
/// not share, and a hash of its Markdown.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Version {
    pub(crate) id: DocumentId,
    pub(crate) hash: u64,
}

impl Version {
    fn opaque(self) -> String {
        format!("{:x}-{:016x}", self.id.get(), self.hash)
    }

    pub(crate) fn etag(self) -> HeaderValue {
        HeaderValue::from_str(&format!("\"{}\"", self.opaque()))
            .expect("hex digits are a valid header")
    }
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

    /// Whether the answer tells more than that the document exists, namely if it
    /// is at a version that the client names.
    pub(crate) fn name_a_version(&self) -> bool {
        [&self.if_match, &self.if_none_match]
            .into_iter()
            .any(|tags| matches!(tags, Some(Tags::Listed(_))))
    }

    /// `current` is `None` without a document, and holds `None` if its hash is unknown.
    pub(crate) fn hold(&self, current: Option<Option<Version>>) -> bool {
        let matches = |tags: &Tags, weak_too: bool| match (tags, current) {
            (_, None) => false,
            (Tags::Any, Some(_)) => true,
            (Tags::Listed(_), Some(None)) => false,
            (Tags::Listed(tags), Some(Some(version))) => {
                let current = version.opaque();
                tags.iter()
                    .any(|t| t.opaque == current && (weak_too || !t.weak))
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

    const NOW: Version = version(0x1f, 0xab);
    const TAG: &str = "\"1f-00000000000000ab\"";

    const fn version(id: u32, hash: u64) -> Version {
        Version {
            id: DocumentId::new(id),
            hash,
        }
    }

    fn conditions(name: HeaderName, value: &str) -> Result<Preconditions, String> {
        let mut headers = HeaderMap::new();
        headers.insert(name, value.parse().unwrap());
        Preconditions::of(&headers)
    }

    #[test]
    fn the_tag_is_the_quoted_id_and_hash() {
        assert_eq!(NOW.etag(), TAG);
    }

    #[rstest]
    #[case::same(TAG, Some(Some(NOW)), true)]
    #[case::changed(TAG, Some(Some(version(0x1f, 1))), false)]
    #[case::recreated(TAG, Some(Some(version(0x20, 0xab))), false)]
    #[case::missing(TAG, None, false)]
    #[case::unknown_hash(TAG, Some(None), false)]
    #[case::one_of("\"x,y\" , \"1f-00000000000000ab\"", Some(Some(NOW)), true)]
    #[case::weak("W/\"1f-00000000000000ab\"", Some(Some(NOW)), false)]
    #[case::any("*", Some(None), true)]
    #[case::any_missing("*", None, false)]
    fn if_match(
        #[case] value: &str,
        #[case] current: Option<Option<Version>>,
        #[case] holds: bool,
    ) {
        let c = conditions(header::IF_MATCH, value).unwrap();
        assert_eq!(c.hold(current), holds);
    }

    #[rstest]
    #[case::same(TAG, Some(Some(NOW)), false)]
    #[case::weak("W/\"1f-00000000000000ab\"", Some(Some(NOW)), false)]
    #[case::changed(TAG, Some(Some(version(0x1f, 1))), true)]
    #[case::recreated(TAG, Some(Some(version(0x20, 0xab))), true)]
    #[case::any("*", Some(Some(NOW)), false)]
    #[case::any_missing("*", None, true)]
    fn if_none_match(
        #[case] value: &str,
        #[case] current: Option<Option<Version>>,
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
        assert!(Preconditions::of(&headers).unwrap().hold(Some(Some(NOW))));
    }
}
