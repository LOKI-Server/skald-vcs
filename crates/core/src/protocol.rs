use crate::Id;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_NEGOTIATION: usize = 512;
pub const MAX_REFS: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Refs {
    pub version: u32,
    pub default_branch: String,
    pub branches: BTreeMap<String, Id>,
    pub tags: BTreeMap<String, Id>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub expected: Option<Id>,
    pub target: Option<Id>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Objects {
    pub ids: Vec<Id>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lock {
    pub owner: String,
    pub expires: i64,
}

/// The header carrying the generation a secret writer last observed. A write
/// with a stale value is refused instead of overwriting someone else's change.
pub const EXPECTED: &str = "skald-expected";
/// The value of that header for a secret that does not exist yet.
pub const UNBORN: &str = "none";

/// One secret as advertised to a reader with secret access. The sealed
/// payload's storage name never leaves the server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SecretEntry {
    pub size: u64,
    pub generation: u64,
    pub modified: i64,
    pub author: String,
}

/// A repository's protected paths and the secrets stored for them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SecretListing {
    pub version: u32,
    pub generation: u64,
    pub rules: String,
    pub rules_generation: u64,
    pub secrets: BTreeMap<String, SecretEntry>,
}

/// A replacement set of protected paths.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRulesUpdate {
    pub expected: u64,
    pub rules: String,
}
