use crate::store::containing_dir;
use rstest::rstest;
use std::path::Path;

#[rstest]
#[case("store.mq-db", ".")]
#[case("./store.mq-db", ".")]
#[case("dir/store.mq-db", "dir")]
#[case("/abs/store.mq-db", "/abs")]
fn bare_file_names_resolve_to_the_current_directory(#[case] path: &str, #[case] expected: &str) {
    assert_eq!(containing_dir(Path::new(path)), Path::new(expected));
}
