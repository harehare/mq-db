//! `key new`.

use crate::cli::{KeyArgs, KeyCommands};
use crate::serve::keys::{FileKey, hash_secret, hex, new_secret};

pub(crate) fn key(args: KeyArgs) -> anyhow::Result<()> {
    match args.command {
        KeyCommands::New { id, scopes } => {
            let secret = new_secret()?;
            let entry = FileKey {
                id,
                sha256: hex(&hash_secret(&secret)),
                scopes,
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
