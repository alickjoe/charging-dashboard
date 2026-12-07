//! Fernet secret encryption, interoperable with `cryptography.fernet`.

use std::path::PathBuf;
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

static FERNET: OnceLock<fernet::Fernet> = OnceLock::new();

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

pub fn key_path() -> PathBuf {
    if let Ok(p) = std::env::var("AIDBQUERY_KEY_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let home = || std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
    let base = if cfg!(windows) {
        match std::env::var("APPDATA") {
            Ok(v) if !v.is_empty() => PathBuf::from(v),
            _ => PathBuf::from(home()),
        }
    } else {
        match std::env::var("XDG_CONFIG_HOME") {
            Ok(v) if !v.is_empty() => PathBuf::from(v),
            _ => PathBuf::from(home()).join(".config"),
        }
    };
    base.join("aidbquery").join("secret.key")
}

fn load_or_create_key() -> String {
    let path = key_path();
    if path.exists() {
        if let Ok(k) = std::fs::read_to_string(&path) {
            return k.trim().to_string();
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let key = fernet::Fernet::generate_key();
    if let Err(e) = std::fs::write(&path, key.as_bytes()) {
        tracing::error!("failed to write key file {}: {e}", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    key
}

fn fernet() -> &'static fernet::Fernet {
    FERNET.get_or_init(|| {
        let key = load_or_create_key();
        fernet::Fernet::new(&key).unwrap_or_else(|| {
            // Python would raise on an invalid key; fail loudly here too.
            panic!("invalid Fernet key in {}", key_path().display())
        })
    })
}

pub fn encrypt(s: &str) -> String {
    fernet().encrypt(s.as_bytes())
}

fn fernet_decrypt(s: &str) -> Option<Vec<u8>> {
    fernet().decrypt(s).ok()
}

/// `base64.b64decode(s)` (non-validating) followed by UTF-8 decode.
fn decode_legacy(s: &str) -> Option<String> {
    let filtered: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    let bytes = LENIENT.decode(filtered.as_bytes()).ok()?;
    String::from_utf8(bytes).ok()
}

pub fn is_legacy_base64(s: &str) -> bool {
    if fernet_decrypt(s).is_some() {
        return false;
    }
    LENIENT.decode(s.as_bytes()).is_ok()
}

pub fn decrypt(s: &str) -> String {
    if let Some(b) = fernet_decrypt(s) {
        if let Ok(t) = String::from_utf8(b) {
            return t;
        }
    }
    decode_legacy(s).unwrap_or_else(|| s.to_string())
}

pub fn migrate_value(s: &str) -> Option<String> {
    if !s.is_empty() && is_legacy_base64(s) {
        Some(encrypt(&decode_legacy(s).unwrap_or_default()))
    } else {
        None
    }
}
