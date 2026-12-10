use crate::store::*;

#[test]
fn parse_lowercases() {
    assert_eq!(DatabaseAlias::parse("Other").unwrap().as_str(), "other");
}

#[test]
fn parse_rejects_empty() {
    assert!(DatabaseAlias::parse("").is_err());
}

#[test]
fn parse_rejects_reserved_names_case_insensitively() {
    for reserved in ["main", "BLOCKS", "Documents"] {
        let err = DatabaseAlias::parse(reserved).unwrap_err();
        assert!(err.to_string().contains("reserved"));
    }
}
