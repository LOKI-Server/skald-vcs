//! Repository secrets: protected paths and their contents.
//!
//! Secrets are repository-scoped. They are not objects, they never enter the
//! commit graph, and switching branches or revisions leaves them untouched. A
//! `.skaldsecrets` file names the protected files and directories. Their
//! contents live in a `secrets` directory beside the object store, sealed at
//! rest with a per-repository data key. The host supplies the wrapping key that
//! opens that data key, so a repository carries its own secrets wherever it
//! goes without the host's other repositories travelling with it.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use crate::{MAX_OBJECT, valid_path};
use std::collections::{BTreeMap, BTreeSet};

pub const SECRETS_VERSION: u32 = 1;
/// The repository-scoped file that names every protected path.
pub const SECRETS_FILE: &str = ".skaldsecrets";
pub const MAX_SECRET: usize = MAX_OBJECT;
pub const MAX_SECRETS: usize = 4096;
pub const MAX_RULES: usize = 1024;
pub const MAX_RULE_TEXT: usize = 256 * 1024;

/// The protected paths of one repository.
///
/// A rule is a literal root-relative path. It protects that path and every path
/// beneath it. `.skaldsecrets` itself is always protected, so it can never be
/// committed as tracked content.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SecretRules(BTreeSet<String>);

impl SecretRules {
    /// Parse the contents of a `.skaldsecrets` file. Blank lines and lines
    /// starting with `#` are ignored. Every other line is one root-relative
    /// path using forward slashes.
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(
            text.len() <= MAX_RULE_TEXT,
            "{SECRETS_FILE} exceeds its size limit"
        );
        let mut rules = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            rules.insert(line)?;
        }
        Ok(rules)
    }

    /// Add one path. Accepts backslashes, a leading `./`, and a trailing slash.
    pub fn insert(&mut self, path: &str) -> Result<bool> {
        let path = normalize(path)?;
        ensure!(
            self.0.contains(&path) || self.0.len() < MAX_RULES,
            "protected path limit reached"
        );
        Ok(self.0.insert(path))
    }

    /// Remove one path and every rule beneath it.
    pub fn remove(&mut self, path: &str) -> Result<bool> {
        let path = normalize(path)?;
        let before = self.0.len();
        self.0.retain(|rule| !covers(&path, rule));
        Ok(self.0.len() != before)
    }

    /// The canonical text of a `.skaldsecrets` file: sorted, one path per line.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for rule in &self.0 {
            text.push_str(rule);
            text.push('\n');
        }
        text
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether this path is a secret rather than tracked content.
    pub fn protects(&self, path: &str) -> bool {
        path == SECRETS_FILE || self.0.iter().any(|rule| covers(rule, path))
    }

    /// Whether any protected path lies inside this directory.
    pub fn blocks(&self, directory: &str) -> bool {
        if directory.is_empty() {
            return !self.0.is_empty();
        }
        let prefix = format!("{directory}/");
        self.0.iter().any(|rule| rule.starts_with(&prefix))
    }
}

/// Whether `rule` covers `path`, meaning they are equal or `rule` is an ancestor.
fn covers(rule: &str, path: &str) -> bool {
    path == rule
        || path
            .strip_prefix(rule)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn normalize(path: &str) -> Result<String> {
    let replaced = path.replace('\\', "/");
    let trimmed = replaced.trim().trim_end_matches('/');
    let path = trimmed.strip_prefix("./").unwrap_or(trimmed);
    valid_path(path)?;
    Ok(path.into())
}

/// One stored secret. `blob` names its sealed file and stays on the server.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRecord {
    pub blob: String,
    pub size: u64,
    pub generation: u64,
    pub modified: i64,
    pub author: String,
}

/// The repository-scoped secret index, stored unsealed. It holds no secret
/// contents, so a host can read the protected paths and sizes without the key.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretIndex {
    pub version: u32,
    pub generation: u64,
    pub rules: String,
    pub rules_generation: u64,
    pub entries: BTreeMap<String, SecretRecord>,
}

impl Default for SecretIndex {
    fn default() -> Self {
        Self {
            version: SECRETS_VERSION,
            generation: 0,
            rules: String::new(),
            rules_generation: 0,
            entries: BTreeMap::new(),
        }
    }
}

impl SecretIndex {
    pub fn rules(&self) -> Result<SecretRules> {
        SecretRules::parse(&self.rules)
    }

    pub fn bytes(&self) -> u64 {
        self.entries.values().map(|entry| entry.size).sum()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(text: &str) -> Result<Vec<u8>> {
    ensure!(
        text.len().is_multiple_of(2) && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid hexadecimal value"
    );
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(Into::into))
        .collect()
}

#[cfg(feature = "server")]
mod sealing {
    use super::*;
    use chacha20poly1305::{
        XChaCha20Poly1305, XNonce,
        aead::{Aead, KeyInit, OsRng, Payload, rand_core::RngCore},
    };

    const NONCE: usize = 24;
    /// Separates the wrapped data key from sealed secret payloads.
    const KEY_CONTEXT: &[u8] = b"skald secret key v1";

    /// A 32-byte symmetric key. Hosts wrap a repository's data key with one of
    /// these and never need to hold the plaintext secrets themselves.
    #[derive(Clone)]
    pub struct Key([u8; 32]);

    impl Key {
        pub fn random() -> Self {
            let mut bytes = [0u8; 32];
            OsRng.fill_bytes(&mut bytes);
            Self(bytes)
        }

        pub fn from_bytes(bytes: [u8; 32]) -> Self {
            Self(bytes)
        }

        pub fn to_bytes(&self) -> [u8; 32] {
            self.0
        }

        /// Derive a key from lower-entropy material, such as an export passphrase.
        pub fn derive(context: &str, material: &[u8]) -> Self {
            Self(blake3::derive_key(context, material))
        }

        pub fn parse(text: &str) -> Result<Self> {
            let bytes = unhex(text)?;
            Ok(Self(
                bytes
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid key"))?,
            ))
        }
    }

    impl std::fmt::Debug for Key {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Key(..)")
        }
    }

    /// Seal `plaintext` as a random nonce followed by the AEAD ciphertext.
    pub(crate) fn seal(key: &Key, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
        let cipher = XChaCha20Poly1305::new((&key.0).into());
        let mut nonce = [0u8; NONCE];
        OsRng.fill_bytes(&mut nonce);
        let sealed = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("could not seal secret"))?;
        let mut output = Vec::with_capacity(NONCE + sealed.len());
        output.extend_from_slice(&nonce);
        output.extend(sealed);
        Ok(output)
    }

    pub(crate) fn open(key: &Key, aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
        ensure!(sealed.len() > NONCE, "sealed secret is truncated");
        let (nonce, body) = sealed.split_at(NONCE);
        XChaCha20Poly1305::new((&key.0).into())
            .decrypt(XNonce::from_slice(nonce), Payload { msg: body, aad })
            .map_err(|_| anyhow::anyhow!("could not open secret; the key does not match"))
    }

    /// The additional data bound into a secret payload, so a sealed blob cannot
    /// be moved to another path or replayed as an earlier version.
    pub(crate) fn payload_context(path: &str, generation: u64) -> Vec<u8> {
        format!("skald secret v1\0{path}\0{generation}").into_bytes()
    }

    pub(crate) fn wrap_key(wrapping: &Key, data: &Key) -> Result<String> {
        Ok(hex(&seal(wrapping, KEY_CONTEXT, &data.0)?))
    }

    pub(crate) fn unwrap_key(wrapping: &Key, wrapped: &str) -> Result<Key> {
        let bytes = open(wrapping, KEY_CONTEXT, &unhex(wrapped)?)?;
        Ok(Key(bytes.try_into().map_err(|_| {
            anyhow::anyhow!("wrapped key has the wrong length")
        })?))
    }

    /// A new random name for a sealed blob. Names carry no content, so equal
    /// secrets are indistinguishable on disk.
    pub(crate) fn blob_name() -> String {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        hex(&bytes)
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct WrappedKey {
        pub version: u32,
        pub wrapped: String,
    }
}

#[cfg(feature = "server")]
pub use sealing::Key;
#[cfg(feature = "server")]
pub(crate) use sealing::{
    WrappedKey, blob_name, open, payload_context, seal, unwrap_key, wrap_key,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_cover_a_path_and_its_descendants_only() {
        let rules = SecretRules::parse(
            "# credentials\n\nConfig/Secrets\n.env\n./Keys/signing.p12\nAssets\\keys/\n",
        )
        .unwrap();
        assert!(rules.protects(".env"));
        assert!(rules.protects("Config/Secrets"));
        assert!(rules.protects("Config/Secrets/aws.json"));
        assert!(rules.protects("Keys/signing.p12"));
        assert!(rules.protects("Assets/keys/private.pem"));
        assert!(rules.protects(SECRETS_FILE));
        assert!(!rules.protects("Config/Secretsish"));
        assert!(!rules.protects("Config"));
        assert!(!rules.protects(".envrc"));
        assert!(rules.blocks("Config"));
        assert!(!rules.blocks("Source"));
        assert_eq!(
            rules.text(),
            ".env\nAssets/keys\nConfig/Secrets\nKeys/signing.p12\n"
        );
    }

    #[test]
    fn removing_a_directory_removes_the_rules_beneath_it() {
        let mut rules = SecretRules::parse("Config/a\nConfig/b/c\nOther\n").unwrap();
        assert!(rules.remove("Config").unwrap());
        assert_eq!(rules.text(), "Other\n");
        assert!(!rules.remove("Config").unwrap());
    }

    #[test]
    fn rules_reject_paths_the_format_cannot_store() {
        for bad in ["../escape", "/absolute", "a//b", ".skald/state.json", "nul"] {
            assert!(SecretRules::parse(bad).is_err(), "{bad}");
        }
        assert!(SecretRules::parse("").unwrap().is_empty());
        assert!(SecretRules::parse("# only a comment\n").unwrap().is_empty());
    }

    #[test]
    fn hexadecimal_round_trips_and_rejects_bad_input() {
        assert_eq!(hex(&[0, 15, 255]), "000fff");
        assert_eq!(unhex("000fff").unwrap(), [0, 15, 255]);
        assert!(unhex("abc").is_err());
        assert!(unhex("zz").is_err());
    }
}
