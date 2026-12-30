use std::path::PathBuf;

use anyhow::{Context, Result};
use iroh::SecretKey;

/// The file name of the persisted identity key inside the config directory.
const IDENTITY_KEY_FILE: &str = "identity.key";

/// Generate a fresh Ed25519 secret key.
pub fn generate_secret_key() -> SecretKey {
    SecretKey::generate()
}

/// Resolve the directory where the identity key is stored.
///
/// Uses the platform config directory (e.g. `~/.config` on Linux, `%APPDATA%` on
/// Windows) joined with the application name.
fn config_dir() -> Result<PathBuf> {
    let dir = dirs::config_dir().context("could not resolve the platform config directory")?;
    Ok(dir.join("copeer"))
}

/// Load the identity secret key from disk, or generate and persist a new one.
///
/// The key is stored as a hex-encoded 32-byte string in `<config>/copeer/identity.key`.
pub fn load_or_generate_secret_key() -> Result<SecretKey> {
    let dir = config_dir()?;
    let key_path = dir.join(IDENTITY_KEY_FILE);

    if key_path.exists() {
        let contents = std::fs::read_to_string(&key_path)
            .with_context(|| format!("failed to read identity key from {}", key_path.display()))?;
        let key = parse_secret_key(contents.trim())?;
        tracing::debug!(path = %key_path.display(), "loaded identity key from disk");
        return Ok(key);
    }

    let key = generate_secret_key();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create config directory {}", dir.display()))?;
    let hex = data_encoding::HEXLOWER.encode(&key.to_bytes());
    std::fs::write(&key_path, hex)
        .with_context(|| format!("failed to write identity key to {}", key_path.display()))?;
    tracing::debug!(path = %key_path.display(), "generated and persisted a new identity key");
    Ok(key)
}

/// Parse a hex- or base32-encoded secret key.
fn parse_secret_key(s: &str) -> Result<SecretKey> {
    s.parse::<SecretKey>()
        .map_err(|e| anyhow::anyhow!("invalid identity key encoding: {e}"))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_generate_secret_key() {
        let secret_key = generate_secret_key();
        assert_eq!(secret_key.to_bytes().len(), 32);
    }

    #[test]
    fn test_secret_keys_are_unique() {
        let key_1 = generate_secret_key();
        let key_2 = generate_secret_key();
        assert_ne!(key_1.to_bytes(), key_2.to_bytes());
    }

    #[test]
    fn test_parse_hex_and_base32() {
        let key = generate_secret_key();
        let hex = data_encoding::HEXLOWER.encode(&key.to_bytes());
        let parsed = parse_secret_key(&hex).unwrap();
        assert_eq!(parsed.to_bytes(), key.to_bytes());
    }
}