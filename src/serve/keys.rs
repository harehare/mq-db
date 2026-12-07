//! API keys and what each may do.

use std::{path::Path, sync::Arc};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One thing a key may be allowed to do. Scopes are independent: `write`
/// does not include `read`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Scope {
    /// Queries that change nothing, and `/mq`.
    Read,
    /// `INSERT`, `UPDATE`, `DELETE`.
    Write,
    /// `CREATE`, `DROP`, `ALTER` and every other statement that is not a plain read or write.
    Schema,
    /// `PUT` and `DELETE /documents`.
    Documents,
    /// `/metrics` and `/version`.
    Metrics,
}

impl Scope {
    const ALL: [Scope; 5] = [
        Scope::Read,
        Scope::Write,
        Scope::Schema,
        Scope::Documents,
        Scope::Metrics,
    ];

    fn bit(self) -> u8 {
        1 << (self as u8)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Write => "write",
            Scope::Schema => "schema",
            Scope::Documents => "documents",
            Scope::Metrics => "metrics",
        }
    }
}

/// A set of scopes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct Scopes(u8);

impl Scopes {
    pub(crate) fn of(scopes: &[Scope]) -> Self {
        Scopes(scopes.iter().fold(0, |acc, s| acc | s.bit()))
    }

    pub(crate) fn all() -> Self {
        Self::of(&Scope::ALL)
    }

    pub(crate) fn has(self, scope: Scope) -> bool {
        self.0 & scope.bit() != 0
    }
}

/// Who a request is and what it may do. Handlers check it.
#[derive(Clone, Debug)]
pub(crate) struct Access {
    pub(crate) key_id: Arc<str>,
    pub(crate) scopes: Scopes,
}

impl Access {
    pub(crate) fn full(key_id: &str) -> Self {
        Access {
            key_id: key_id.into(),
            scopes: Scopes::all(),
        }
    }

    pub(crate) fn has(&self, scope: Scope) -> bool {
        self.scopes.has(scope)
    }
}

#[derive(Clone, Debug)]
struct Entry {
    id: Arc<str>,
    hash: [u8; 32],
    scopes: Scopes,
}

/// The keys a server accepts. Secrets are kept only as SHA-256 hashes.
#[derive(Clone, Debug, Default)]
pub(crate) struct KeySet {
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    keys: Vec<FileKey>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileKey {
    pub(crate) id: String,
    pub(crate) sha256: String,
    pub(crate) scopes: Vec<Scope>,
}

/// Keys shorter than this draw a startup warning.
pub(crate) const MIN_KEY_LEN: usize = 16;

/// A plain SHA-256 is enough only because keys are high-entropy random values
/// (see `new_secret`); it would be too fast for human-chosen passwords.
pub(crate) fn hash_secret(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl KeySet {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Adds a key given by its secret (for `--api-key` and `--read-api-key`).
    pub(crate) fn with_secret(mut self, id: &str, secret: &str, scopes: Scopes) -> Self {
        self.entries.push(Entry {
            id: id.into(),
            hash: hash_secret(secret),
            scopes,
        });
        self
    }

    /// Adds the keys of a keys file, refusing a file that would leave the
    /// server open or ambiguous: no keys, a repeated id or secret, a key with
    /// no scope, or an id that clashes with one already present.
    pub(crate) fn with_file(mut self, text: &str) -> anyhow::Result<Self> {
        let file: File =
            serde_json::from_str(text).map_err(|e| anyhow::anyhow!("invalid keys file: {e}"))?;
        if file.keys.is_empty() {
            anyhow::bail!("invalid keys file: it lists no keys, which would leave the server open");
        }
        for k in file.keys {
            if !valid_id(&k.id) {
                anyhow::bail!(
                    "invalid keys file: key id {:?} must be 1-64 characters of letters, digits, '.', '_' or '-'",
                    k.id
                );
            }
            if k.scopes.is_empty() {
                anyhow::bail!("invalid keys file: key {:?} has no scopes", k.id);
            }
            let hash = unhex(&k.sha256).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid keys file: key {:?} needs a 64-digit hexadecimal sha256",
                    k.id
                )
            })?;
            if self.entries.iter().any(|e| &*e.id == k.id.as_str()) {
                anyhow::bail!("invalid keys file: key id {:?} is used twice", k.id);
            }
            if self.entries.iter().any(|e| e.hash == hash) {
                anyhow::bail!(
                    "invalid keys file: key {:?} has the same secret as another key",
                    k.id
                );
            }
            self.entries.push(Entry {
                id: k.id.into(),
                hash,
                scopes: Scopes::of(&k.scopes),
            });
        }
        Ok(self)
    }

    pub(crate) fn with_file_at(self, path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read keys file {}: {e}", path.display()))?;
        self.with_file(&text)
    }

    /// The access a secret gives, or `None` if it is not a key. Looks at every
    /// key whatever the answer, so timing does not say which prefix matched.
    pub(crate) fn authenticate(&self, secret: &str) -> Option<Access> {
        let hash = hash_secret(secret);
        let mut found = None;
        for e in &self.entries {
            let same = e
                .hash
                .iter()
                .zip(hash.iter())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0;
            if same && found.is_none() {
                found = Some(Access {
                    key_id: e.id.clone(),
                    scopes: e.scopes,
                });
            }
        }
        found
    }
}

/// A new random secret.
pub(crate) fn new_secret() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness available: {e}"))?;
    Ok(format!("mqk_{}", hex(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, secret: &str, scopes: &str) -> String {
        format!(
            r#"{{"id":"{id}","sha256":"{}","scopes":[{scopes}]}}"#,
            hex(&hash_secret(secret))
        )
    }

    fn file(entries: &[String]) -> String {
        format!(r#"{{"keys":[{}]}}"#, entries.join(","))
    }

    #[test]
    fn a_key_gives_exactly_its_scopes() {
        let set = KeySet::default()
            .with_file(&file(&[
                entry("w", "sw", r#""read","write""#),
                entry("m", "sm", r#""metrics""#),
            ]))
            .unwrap();
        let w = set.authenticate("sw").unwrap();
        assert_eq!(&*w.key_id, "w");
        assert!(w.has(Scope::Read) && w.has(Scope::Write));
        assert!(!w.has(Scope::Schema) && !w.has(Scope::Documents) && !w.has(Scope::Metrics));
        let m = set.authenticate("sm").unwrap();
        assert!(m.has(Scope::Metrics) && !m.has(Scope::Read));
        assert!(set.authenticate("sw ").is_none());
        assert!(set.authenticate("").is_none());
        assert!(set.authenticate(&hex(&hash_secret("sw"))).is_none()); // the hash is not the secret
    }

    #[test]
    fn a_keys_file_that_would_be_unsafe_or_ambiguous_is_refused() {
        let one = entry("a", "s1", r#""read""#);
        let bad = |text: &str, expect: &str| {
            let err = KeySet::default().with_file(text).unwrap_err().to_string();
            assert!(err.contains(expect), "{err}");
        };
        bad(r#"{"keys":[]}"#, "no keys");
        bad("not json", "invalid keys file");
        bad(r#"{"keys":[],"extra":1}"#, "extra");
        bad(&file(&[entry("a", "s", "")]), "no scopes");
        bad(&file(&[entry("a", "s", r#""admin""#)]), "admin");
        bad(&file(&[entry("bad id", "s", r#""read""#)]), "key id");
        bad(&file(&[entry("", "s", r#""read""#)]), "key id");
        bad(
            &file(&[one.clone(), entry("a", "s2", r#""read""#)]),
            "used twice",
        );
        bad(
            &file(&[one.clone(), entry("b", "s1", r#""read""#)]),
            "same secret",
        );
        bad(
            r#"{"keys":[{"id":"a","sha256":"abc","scopes":["read"]}]}"#,
            "sha256",
        );
        bad(
            &format!(
                r#"{{"keys":[{{"id":"a","sha256":"{}","scopes":["read"],"note":"x"}}]}}"#,
                hex(&hash_secret("s"))
            ),
            "note",
        );
    }

    #[test]
    fn keys_from_the_command_line_and_a_file_share_one_namespace() {
        let base = KeySet::default().with_secret("api-key", "main", Scopes::all());
        let err = base
            .clone()
            .with_file(&file(&[entry("api-key", "other", r#""read""#)]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("used twice"), "{err}");
        let err = base
            .clone()
            .with_file(&file(&[entry("x", "main", r#""read""#)]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("same secret"), "{err}");
        let both = base
            .with_file(&file(&[entry("x", "other", r#""read""#)]))
            .unwrap();
        assert!(both.authenticate("main").unwrap().has(Scope::Schema));
        assert!(!both.authenticate("other").unwrap().has(Scope::Schema));
    }

    #[test]
    fn new_secrets_are_long_and_different() {
        let (a, b) = (new_secret().unwrap(), new_secret().unwrap());
        assert_ne!(a, b);
        assert!(a.starts_with("mqk_") && a.len() == 4 + 64);
    }

    #[test]
    fn hashes_round_trip_through_hex() {
        let h = hash_secret("abc");
        assert_eq!(unhex(&hex(&h)), Some(h));
        assert_eq!(unhex("zz"), None);
        assert_eq!(unhex(&"é".repeat(32)), None);
    }
}
