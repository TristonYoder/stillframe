//! API key and guest link token formats.

use super::*;

/// Every API key token starts with this, so it is never mistaken for a device token or a JWT.
pub const KEY_PREFIX: &str = "sfk_";

/// Guest link token: `sgr_` + 192-bit hex + checksum; hashed at rest.
pub const GUEST_PREFIX: &str = "sgr_";

const TOKEN_BODY_LEN: usize = 48; // 24 random bytes, hex
const TOKEN_CHECK_LEN: usize = 8; // 4 SHA-256 bytes over prefix + body, hex

fn token_checksum(prefix: &str, body: &str) -> String {
    hex::encode(&sha2::Sha256::digest(format!("{prefix}{body}").as_bytes())[..TOKEN_CHECK_LEN / 2])
}

fn generate_token(prefix: &str) -> String {
    let mut raw = [0u8; TOKEN_BODY_LEN / 2];
    rand::fill(&mut raw[..]);
    let body = hex::encode(raw);
    format!("{prefix}{body}{}", token_checksum(prefix, &body))
}

fn token_well_formed(token: &str, prefix: &str) -> bool {
    let Some(rest) = token.strip_prefix(prefix) else {
        return false;
    };
    if rest.len() != TOKEN_BODY_LEN + TOKEN_CHECK_LEN
        || !rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    let (body, check) = rest.split_at(TOKEN_BODY_LEN);
    bool::from(
        token_checksum(prefix, body)
            .as_bytes()
            .ct_eq(check.as_bytes()),
    )
}

/// Key: `sfk_` + 192-bit hex + checksum; checksum catches typos/scanners, no secrecy.
pub fn generate_key() -> String {
    generate_token(KEY_PREFIX)
}

/// True when `token` has the key shape and its checksum matches.
pub fn key_well_formed(token: &str) -> bool {
    token_well_formed(token, KEY_PREFIX)
}

pub fn generate_guest_token() -> String {
    generate_token(GUEST_PREFIX)
}

pub fn guest_well_formed(token: &str) -> bool {
    token_well_formed(token, GUEST_PREFIX)
}
