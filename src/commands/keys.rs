//! `key new`.

use crate::cli::{KeyArgs, KeyCommands};
use crate::serve::keys::{FileKey, expiry_after, hash_secret, hex, new_secret};

pub(crate) fn key(args: KeyArgs) -> anyhow::Result<()> {
    match args.command {
        KeyCommands::New {
            id,
            scopes,
            expires_in,
        } => {
            let expires_at = expires_in
                .map(|ttl| expiry_after(std::time::SystemTime::now(), ttl))
                .transpose()?;
            let secret = new_secret()?;
            let entry = FileKey {
                id,
                sha256: hex(&hash_secret(&secret)),
                scopes,
                expires_at,
            };
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({ "secret": secret, "entry": entry })
                )?
            );
            Ok(())
        }
    }
}
