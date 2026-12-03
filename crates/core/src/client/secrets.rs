//! Repository secrets in a working copy.
//!
//! Secrets live at their own paths in the working directory and are never
//! tracked content, so staging, committing, branch switches and garbage
//! collection all leave them alone. Synchronization rides along with clone,
//! fetch, pull and push: contents travel only to accounts the server says have
//! secret access, and a secret changed on both sides is reported rather than
//! merged or overwritten.

use super::{Direction, Remote, Repository, State, network, safe_metadata};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use crate::{
    protocol::SecretListing,
    read_bounded,
    secrets::{MAX_SECRET, SECRETS_FILE, SecretRules},
    sync_directory, valid_path,
};
use std::{collections::BTreeSet, fs};

/// The protected paths this working copy last agreed with its remote.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct SecretView {
    pub(super) rules: String,
    pub(super) generation: u64,
}

impl SecretView {
    pub(super) fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.generation == 0
    }
}

/// What this working copy last synchronized for one secret. The hash is of the
/// plaintext and never leaves this machine; `remote` records the generation of a
/// change that could not be taken because the local file also moved.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SecretState {
    pub(super) hash: String,
    pub(super) size: u64,
    pub(super) generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) remote: Option<u64>,
}

/// One protected path and how it stands against the last synchronization.
#[derive(Clone, Debug, Serialize)]
pub struct SecretFile {
    pub path: String,
    pub state: &'static str,
    pub size: u64,
}

pub(super) const SYNCED: &str = "synced";
pub(super) const MODIFIED: &str = "modified";
pub(super) const NEW: &str = "new";
pub(super) const MISSING: &str = "missing";
pub(super) const CONFLICT: &str = "conflict";
pub(super) const BLOCKED: &str = "blocked";
pub(super) const UNAVAILABLE: &str = "unavailable";

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

impl State {
    pub(super) fn secret_rules(&self) -> Result<SecretRules> {
        SecretRules::parse(&self.secret_view.rules)
    }
}

impl Repository {
    /// Every protected path this working copy knows about, with its state.
    pub fn secrets(&self) -> Result<Vec<SecretFile>> {
        self.with_state(|state, _| self.secret_status(state))
    }

    pub(super) fn secret_status(&self, state: &State) -> Result<Vec<SecretFile>> {
        let rules = state.secret_rules()?;
        let mut paths: BTreeSet<String> = state.secrets.keys().cloned().collect();
        paths.extend(self.protected_files(&rules)?);
        let mut files = Vec::new();
        for path in paths {
            let known = state.secrets.get(&path);
            let present = self.secret_size(&path)?;
            let (state_name, size) = match (known, present) {
                (Some(known), _) if known.remote.is_some() => (CONFLICT, known.size),
                _ if state.index.contains_key(&path) => (BLOCKED, present.unwrap_or_default()),
                (None, Some(size)) => (NEW, size),
                (None, None) => continue,
                (Some(known), None) => (MISSING, known.size),
                (Some(known), Some(size)) if size != known.size => (MODIFIED, size),
                (Some(known), Some(size)) => {
                    let local = self.read_secret(&path)?.unwrap_or_default();
                    (
                        if digest(&local) == known.hash {
                            SYNCED
                        } else {
                            MODIFIED
                        },
                        size,
                    )
                }
            };
            files.push(SecretFile {
                path,
                state: state_name,
                size,
            });
        }
        Ok(files)
    }

    /// Files sitting at protected paths, whether or not they have been synced.
    fn protected_files(&self, rules: &SecretRules) -> Result<BTreeSet<String>> {
        let mut found = BTreeSet::new();
        for rule in rules.paths() {
            let target = self.safe_path(rule)?;
            let Some(metadata) = safe_metadata(&target)? else {
                continue;
            };
            if metadata.is_file() {
                found.insert(rule.to_owned());
            } else {
                self.walk_protected(rule, &mut found)?;
            }
        }
        Ok(found)
    }

    fn walk_protected(&self, directory: &str, found: &mut BTreeSet<String>) -> Result<()> {
        ensure!(
            found.len() <= crate::secrets::MAX_SECRETS,
            "protected paths exceed the secret limit"
        );
        for child in fs::read_dir(self.safe_path(directory)?)? {
            let child = child?;
            let name = child.file_name();
            let name = name.to_str().context("protected path is not UTF-8")?;
            let path = format!("{directory}/{name}");
            valid_path(&path)?;
            match safe_metadata(&child.path())? {
                Some(metadata) if metadata.is_dir() => self.walk_protected(&path, found)?,
                Some(_) => {
                    found.insert(path);
                }
                None => (),
            }
        }
        Ok(())
    }

    fn secret_size(&self, path: &str) -> Result<Option<u64>> {
        let target = self.safe_path(path)?;
        Ok(safe_metadata(&target)?
            .filter(fs::Metadata::is_file)
            .map(|metadata| metadata.len()))
    }

    fn read_secret(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let target = self.safe_path(path)?;
        if self.secret_size(path)?.is_none() {
            return Ok(None);
        }
        Ok(Some(read_bounded(fs::File::open(target)?, MAX_SECRET)?))
    }

    /// Replace a secret's working file in one rename, as checkout does.
    fn write_secret(&self, path: &str, bytes: &[u8]) -> Result<()> {
        let target = self.safe_path(path)?;
        if let Some(metadata) = safe_metadata(&target)? {
            ensure!(
                metadata.is_file(),
                "a directory occupies the protected path {path}"
            );
        }
        let parent = target.parent().context("missing secret parent")?;
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        std::io::Write::write_all(&mut temp, bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&target)?;
        sync_directory(parent)
    }

    fn remove_secret(&self, path: &str) -> Result<()> {
        let target = self.safe_path(path)?;
        if safe_metadata(&target)?.is_some_and(|metadata| metadata.is_file()) {
            fs::remove_file(&target)?;
        }
        Ok(())
    }

    /// Synchronize secrets with one remote. A remote that stores none, or one
    /// this account cannot read secrets from, is not an error: the working copy
    /// simply carries no secret contents.
    pub(super) fn secret_sync(
        &self,
        state: &mut State,
        remote: &Remote,
        direction: Direction,
    ) -> Result<Vec<SecretFile>> {
        let Some(listing) = remote.secrets()? else {
            return Ok(state
                .secrets
                .iter()
                .map(|(path, known)| SecretFile {
                    path: path.clone(),
                    state: UNAVAILABLE,
                    size: known.size,
                })
                .collect());
        };
        self.sync_rules(state, remote, &listing, direction)?;
        let rules = state.secret_rules()?;
        let mut published = BTreeSet::new();
        for (path, entry) in &listing.secrets {
            if !rules.protects(path) || state.index.contains_key(path) {
                continue;
            }
            if self.sync_one(state, remote, path, entry.generation, direction)? {
                published.insert(path.clone());
            }
        }
        // A file at a newly protected path has no entry to compare against yet.
        if direction == Direction::Both {
            for path in self.protected_files(&rules)? {
                if listing.secrets.contains_key(&path) || state.index.contains_key(&path) {
                    continue;
                }
                let Some(local) = self.read_secret(&path)? else {
                    continue;
                };
                if remote.secret_write(&path, None, local.clone())? {
                    state.secrets.insert(
                        path.clone(),
                        SecretState {
                            hash: digest(&local),
                            size: local.len() as u64,
                            generation: 0,
                            remote: None,
                        },
                    );
                    published.insert(path);
                }
            }
        }
        // One more listing settles the generations of everything just published.
        let settled = if published.is_empty() {
            None
        } else {
            remote.secrets()?
        };
        let advertised = &settled.as_ref().unwrap_or(&listing).secrets;
        for path in &published {
            if let (Some(known), Some(entry)) = (state.secrets.get_mut(path), advertised.get(path))
            {
                known.generation = entry.generation;
            }
        }
        // A secret the repository no longer stores goes too, unless the working
        // file has local changes worth keeping.
        let forgotten: Vec<_> = state
            .secrets
            .keys()
            .filter(|path| !advertised.contains_key(*path))
            .cloned()
            .collect();
        for path in forgotten {
            let known = state
                .secrets
                .remove(&path)
                .context("missing secret state")?;
            if self
                .read_secret(&path)?
                .is_some_and(|local| digest(&local) == known.hash)
            {
                self.remove_secret(&path)?;
            }
        }
        self.save(state)?;
        self.secret_status(state)
    }

    /// Reconcile the protected paths. A local edit to `.skaldsecrets` is
    /// published when the remote has not moved; otherwise the remote wins and
    /// the local edit is reported as a conflict.
    fn sync_rules(
        &self,
        state: &mut State,
        remote: &Remote,
        listing: &SecretListing,
        direction: Direction,
    ) -> Result<()> {
        let local = self
            .read_secret(SECRETS_FILE)?
            .map(String::from_utf8)
            .transpose()
            .with_context(|| format!("{SECRETS_FILE} is not UTF-8"))?;
        let edited = local
            .as_deref()
            .is_some_and(|text| text != state.secret_view.rules);
        if let (true, Direction::Both, Some(text)) = (edited, direction, local.as_deref())
            && listing.rules_generation == state.secret_view.generation
        {
            let text = SecretRules::parse(text)?.text();
            if remote.secret_rules(state.secret_view.generation, &text)? {
                state.secret_view = SecretView {
                    rules: text.clone(),
                    generation: state.secret_view.generation + 1,
                };
                self.write_secret(SECRETS_FILE, text.as_bytes())?;
                return Ok(());
            }
        }
        if listing.rules_generation != state.secret_view.generation
            || local.as_deref() != Some(listing.rules.as_str())
        {
            SecretRules::parse(&listing.rules)?;
            state.secret_view = SecretView {
                rules: listing.rules.clone(),
                generation: listing.rules_generation,
            };
            if listing.rules.is_empty() {
                self.remove_secret(SECRETS_FILE)?;
            } else {
                self.write_secret(SECRETS_FILE, listing.rules.as_bytes())?;
            }
        }
        Ok(())
    }

    /// Settle one secret the repository stores. Returns whether it was
    /// published, so the caller can learn its new generation.
    fn sync_one(
        &self,
        state: &mut State,
        remote: &Remote,
        path: &str,
        generation: u64,
        direction: Direction,
    ) -> Result<bool> {
        let local = self.read_secret(path)?;
        let known = state.secrets.get(path).cloned();
        match (known, local) {
            // No working file: take the repository's, as a clone does.
            (_, None) => {
                self.take_secret(state, remote, path, generation)?;
                Ok(false)
            }
            // Never synchronized, yet a file already sits at this path. Replace
            // neither side; `secrets resolve` settles it.
            (None, Some(local)) => {
                state.secrets.insert(
                    path.into(),
                    SecretState {
                        hash: String::new(),
                        size: local.len() as u64,
                        generation,
                        remote: Some(generation),
                    },
                );
                Ok(false)
            }
            (Some(known), Some(local)) => {
                let changed = digest(&local) != known.hash;
                let moved = known.generation != generation;
                if !changed && !moved {
                    return Ok(false);
                }
                if !changed {
                    self.take_secret(state, remote, path, generation)?;
                    return Ok(false);
                }
                if moved {
                    if let Some(known) = state.secrets.get_mut(path) {
                        known.remote = Some(generation);
                    }
                    return Ok(false);
                }
                if direction == Direction::Down {
                    return Ok(false);
                }
                if remote.secret_write(path, Some(generation), local.clone())? {
                    state.secrets.insert(
                        path.into(),
                        SecretState {
                            hash: digest(&local),
                            size: local.len() as u64,
                            generation,
                            remote: None,
                        },
                    );
                    return Ok(true);
                }
                if let Some(known) = state.secrets.get_mut(path) {
                    known.remote = Some(generation);
                }
                Ok(false)
            }
        }
    }

    fn take_secret(
        &self,
        state: &mut State,
        remote: &Remote,
        path: &str,
        generation: u64,
    ) -> Result<()> {
        let bytes = remote.secret_read(path)?;
        self.write_secret(path, &bytes)?;
        state.secrets.insert(
            path.into(),
            SecretState {
                hash: digest(&bytes),
                size: bytes.len() as u64,
                generation,
                remote: None,
            },
        );
        Ok(())
    }

    /// Add or remove protected paths and publish the change.
    pub fn protect(&self, paths: &[String], remove: bool, token: &str) -> Result<Vec<SecretFile>> {
        ensure!(!paths.is_empty(), "specify paths to protect");
        self.with_state(|state, _| {
            let remote = network::configured(state, "origin", token)?;
            let listing = remote
                .secrets()?
                .context("this remote stores no secrets, or this account has no secret access")?;
            let mut rules = SecretRules::parse(&listing.rules)?;
            for path in paths {
                if remove {
                    rules.remove(path)?;
                } else {
                    rules.insert(path)?;
                }
            }
            let text = rules.text();
            ensure!(
                remote.secret_rules(listing.rules_generation, &text)?,
                "the protected paths changed; synchronize and try again"
            );
            state.secret_view = SecretView {
                rules: text,
                generation: listing.rules_generation + 1,
            };
            self.save(state)?;
            self.secret_sync(state, &remote, Direction::Both)
        })
    }

    /// Remove one secret from the repository and from this working copy.
    pub fn forget_secret(&self, path: &str, token: &str) -> Result<()> {
        valid_path(path)?;
        self.with_state(|state, _| {
            let remote = network::configured(state, "origin", token)?;
            let listing = remote
                .secrets()?
                .context("this remote stores no secrets, or this account has no secret access")?;
            let entry = listing
                .secrets
                .get(path)
                .context("the repository stores no secret at this path")?;
            ensure!(
                remote.secret_remove(path, entry.generation)?,
                "this secret changed; synchronize and try again"
            );
            state.secrets.remove(path);
            self.remove_secret(path)?;
            self.save(state)
        })
    }

    /// Settle a conflicting secret by choosing one side outright.
    pub fn resolve_secret(&self, path: &str, keep_local: bool, token: &str) -> Result<()> {
        valid_path(path)?;
        self.with_state(|state, _| {
            let remote = network::configured(state, "origin", token)?;
            let listing = remote
                .secrets()?
                .context("this remote stores no secrets, or this account has no secret access")?;
            let generation = listing.secrets.get(path).map(|entry| entry.generation);
            if keep_local {
                let local = self
                    .read_secret(path)?
                    .context("there is no local file to keep")?;
                ensure!(
                    remote.secret_write(path, generation, local.clone())?,
                    "this secret changed again; synchronize and try again"
                );
                state.secrets.insert(
                    path.into(),
                    SecretState {
                        hash: digest(&local),
                        size: local.len() as u64,
                        generation: generation.unwrap_or_default() + 1,
                        remote: None,
                    },
                );
            } else {
                let generation =
                    generation.context("the repository stores no secret at this path")?;
                self.take_secret(state, &remote, path, generation)?;
            }
            self.save(state)
        })
    }

    /// Synchronize secrets without touching references.
    pub fn sync_secrets(&self, name: &str, token: &str) -> Result<Vec<SecretFile>> {
        self.with_state(|state, _| {
            let remote = network::configured(state, name, token)?;
            self.secret_sync(state, &remote, Direction::Both)
        })
    }
}
