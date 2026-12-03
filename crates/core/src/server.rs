use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use crate::{
    Id, Kind, Settings, Store, VERSION, atomic_json, disk_lock, now,
    protocol::{Lock, MAX_NEGOTIATION, MAX_REFS, Refs, Update},
    read_bounded, reference,
    secrets::{
        Key, MAX_SECRET, MAX_SECRETS, SECRETS_FILE, SECRETS_VERSION, SecretIndex, SecretRecord,
        SecretRules, WrappedKey, blob_name, open, payload_context, seal, unwrap_key, wrap_key,
    },
    sync_directory, valid_path,
};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug)]
pub struct Conflict;
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reference or lock changed")
    }
}
impl std::error::Error for Conflict {}

#[derive(Serialize, Deserialize)]
struct State {
    refs: Refs,
    locks: BTreeMap<String, Lock>,
}

#[derive(Clone)]
pub struct Hosted {
    root: PathBuf,
    store: Store,
}

impl Hosted {
    pub fn create(root: &Path, default_branch: &str) -> Result<Self> {
        reference(default_branch)?;
        fs::create_dir(root)?;
        let store = Store::create(&root.join("objects"), Settings::default())?;
        let host = Self {
            root: root.to_owned(),
            store,
        };
        host.save(&State {
            refs: Refs {
                version: VERSION,
                default_branch: default_branch.into(),
                branches: BTreeMap::new(),
                tags: BTreeMap::new(),
            },
            locks: BTreeMap::new(),
        })?;
        Ok(host)
    }

    /// Create an independent copy of the complete advertised history.
    /// The source and destination must be hosted in an exclusive administration operation.
    pub fn fork(
        &self,
        root: &Path,
        default: Option<&str>,
        mut reserve: impl FnMut(Id, u64) -> Result<()>,
    ) -> Result<Self> {
        let _source = disk_lock(&self.root.join("writer.lock"))?;
        let mut refs = self.refs()?;
        if let Some(name) = default {
            reference(name)?;
            ensure!(
                name == refs.default_branch || refs.branches.contains_key(name),
                "default branch must exist"
            );
            refs.default_branch = name.into();
        }
        let ids = self
            .store
            .graph(refs.branches.values().chain(refs.tags.values()).copied())?;
        let target = Self::create(root, &refs.default_branch)?;
        let _target = disk_lock(&target.root.join("writer.lock"))?;
        for id in ids {
            let raw = self.store.read(id)?;
            reserve(id, raw.len() as u64 + 1)?;
            target.store.receive(id, &raw)?;
        }
        target.save(&State {
            refs,
            locks: BTreeMap::new(),
        })?;
        Ok(target)
    }

    pub fn open(root: &Path) -> Result<Self> {
        let host = Self {
            root: root.to_owned(),
            store: Store::open(&root.join("objects"), Settings::default())?,
        };
        ensure!(
            host.root.join("refs.json").is_file(),
            "missing repository reference metadata"
        );
        Ok(host)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    fn state(&self) -> Result<State> {
        let state: State = serde_json::from_reader(fs::File::open(self.root.join("refs.json"))?)?;
        ensure!(
            state.refs.version == VERSION,
            "unsupported repository version"
        );
        Ok(state)
    }

    fn save(&self, state: &State) -> Result<()> {
        atomic_json(&self.root.join("refs.json"), state)
    }

    pub fn refs(&self) -> Result<Refs> {
        Ok(self.state()?.refs)
    }

    pub fn set_default_branch(&self, name: &str) -> Result<()> {
        reference(name)?;
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let mut state = self.state()?;
        if state.refs.default_branch != name {
            ensure!(
                state.refs.branches.contains_key(name),
                "default branch must exist"
            );
            state.refs.default_branch = name.into();
            self.save(&state)?;
        }
        Ok(())
    }

    pub fn missing(&self, ids: Vec<Id>) -> Result<Vec<Id>> {
        ensure!(
            ids.len() <= MAX_NEGOTIATION,
            "too many objects in negotiation"
        );
        Ok(ids
            .into_iter()
            .filter(|id| !self.store.contains(*id))
            .collect())
    }

    /// Authorization and quota hooks belong to the embedding service. Quota
    /// reservation runs inside the writer lock before a new object is stored.
    pub fn receive(
        &self,
        id: Id,
        raw: &[u8],
        reserve: impl FnOnce(u64) -> Result<()>,
    ) -> Result<()> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        if !self.store.contains(id) {
            reserve(raw.len() as u64 + 1)?;
        }
        self.store.receive(id, raw)
    }

    pub fn update(&self, tags: bool, name: &str, change: Update) -> Result<()> {
        reference(name)?;
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let mut state = self.state()?;
        let count = state.refs.branches.len() + state.refs.tags.len();
        let refs = if tags {
            &mut state.refs.tags
        } else {
            &mut state.refs.branches
        };
        let old = refs.get(name).copied();
        if old != change.expected {
            return Err(Conflict.into());
        }
        if let Some(target) = change.target {
            ensure!(target.kind() == Kind::Revision, "target must be a revision");
            if old == Some(target) {
                return Ok(());
            }
            ensure!(old.is_some() || count < MAX_REFS, "reference limit reached");
            if let Some(old) = old {
                ensure!(
                    !tags && self.store.is_ancestor(old, target)?,
                    "reference update must fast-forward"
                );
            }
            let trusted = old.into_iter().collect::<HashSet<_>>();
            self.store.validate_history(target, &trusted)?;
            if self.has_secrets() {
                self.store
                    .reject_protected([target], &trusted, &self.index()?.rules()?)?;
            }
            refs.insert(name.into(), target);
        } else {
            ensure!(
                tags || name != state.refs.default_branch,
                "cannot delete default branch"
            );
            refs.remove(name);
        }
        self.save(&state)
    }

    pub fn locks(&self) -> Result<BTreeMap<String, Lock>> {
        let mut locks = self.state()?.locks;
        locks.retain(|_, lock| lock.expires > now());
        Ok(locks)
    }

    pub fn lock(&self, path: &str, owner: &str, seconds: Option<u32>) -> Result<Option<Lock>> {
        valid_path(path)?;
        ensure!(
            !owner.is_empty() && owner.len() <= 256,
            "invalid lock owner"
        );
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let mut state = self.state()?;
        let time = now();
        state.locks.retain(|_, lock| lock.expires > time);
        let key = path.to_uppercase();
        if state
            .locks
            .get(&key)
            .is_some_and(|lock| lock.owner != owner)
        {
            return Err(Conflict.into());
        }
        let result = if let Some(seconds) = seconds {
            ensure!(
                (60..=86_400).contains(&seconds),
                "lock lifetime must be between 60 seconds and 24 hours"
            );
            ensure!(
                state.locks.contains_key(&key) || state.locks.len() < 4096,
                "lock limit reached"
            );
            let lock = Lock {
                owner: owner.into(),
                expires: time + i64::from(seconds),
            };
            state.locks.insert(key, lock.clone());
            Some(lock)
        } else {
            state.locks.remove(&key);
            None
        };
        self.save(&state)?;
        Ok(result)
    }

    fn roots(&self) -> Result<Vec<Id>> {
        let state = self.refs()?;
        Ok(state
            .branches
            .into_values()
            .chain(state.tags.into_values())
            .collect())
    }

    pub fn verify(&self) -> Result<()> {
        self.verify_with([])
    }

    pub fn verify_with(&self, extra: impl IntoIterator<Item = Id>) -> Result<()> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        self.store.verify(self.roots()?.into_iter().chain(extra))
    }

    pub fn gc(&self, grace: Duration) -> Result<usize> {
        self.gc_with(grace, [])
    }

    pub fn gc_with(&self, grace: Duration, extra: impl IntoIterator<Item = Id>) -> Result<usize> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        self.store.collect(
            self.roots()?.into_iter().chain(extra),
            grace.max(Duration::from_secs(86_400)),
        )
    }

    pub fn entry(&self, revision: Id, path: &str) -> Result<crate::Entry> {
        self.store
            .locate(self.store.revision(revision)?.root, path)?
            .context("path does not exist")
    }
}

/// Repository secrets. The contents are sealed at rest under a per-repository
/// data key, while the index keeps only paths, sizes and generations so a host
/// can enforce policy and report usage without holding any key.
impl Hosted {
    fn secret_store(&self) -> PathBuf {
        self.root.join("secrets")
    }

    /// Whether this repository has a secret store. A repository without one
    /// behaves exactly as it did before secrets existed.
    pub fn has_secrets(&self) -> bool {
        self.secret_store().join("key.json").is_file()
    }

    fn index(&self) -> Result<SecretIndex> {
        read_index(&self.secret_store())
    }

    /// The secret index. Readable without a key.
    pub fn secret_index(&self) -> Result<SecretIndex> {
        self.index()
    }

    /// The protected paths. Readable without a key, so reference updates and
    /// dashboards can enforce and display them.
    pub fn secret_rules(&self) -> Result<SecretRules> {
        self.index()?.rules()
    }

    /// Total plaintext bytes held as secrets, for quota accounting.
    pub fn secret_bytes(&self) -> Result<u64> {
        Ok(self.index()?.bytes())
    }

    /// Give this repository a secret store with a fresh random data key, wrapped
    /// under the host's key.
    pub fn create_secrets(&self, wrapping: &Key) -> Result<Secrets> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let store = self.secret_store();
        ensure!(
            !store.join("key.json").exists(),
            "this repository already stores secrets"
        );
        fs::create_dir_all(store.join("data"))?;
        let data = Key::random();
        self.install(&data, wrapping)?;
        Ok(Secrets {
            root: self.root.clone(),
            data,
        })
    }

    fn install(&self, data: &Key, wrapping: &Key) -> Result<()> {
        let store = self.secret_store();
        if !store.join("index.json").is_file() {
            atomic_json(&store.join("index.json"), &SecretIndex::default())?;
        }
        atomic_json(
            &store.join("key.json"),
            &WrappedKey {
                version: SECRETS_VERSION,
                wrapped: wrap_key(wrapping, data)?,
            },
        )
    }

    /// Open the secret store with the host's wrapping key.
    pub fn secrets(&self, wrapping: &Key) -> Result<Secrets> {
        Ok(Secrets {
            root: self.root.clone(),
            data: self.data_key(wrapping)?,
        })
    }

    fn data_key(&self, wrapping: &Key) -> Result<Key> {
        let file = fs::File::open(self.secret_store().join("key.json"))
            .context("this repository stores no secrets")?;
        let wrapped: WrappedKey = serde_json::from_reader(file)?;
        ensure!(
            wrapped.version == SECRETS_VERSION,
            "unsupported secret key version"
        );
        unwrap_key(wrapping, &wrapped.wrapped)
    }

    /// Seal this repository's data key under a separate export key, so one
    /// repository can move to another server without its host's other keys.
    pub fn export_secret_key(&self, wrapping: &Key, export: &Key) -> Result<String> {
        wrap_key(export, &self.data_key(wrapping)?)
    }

    /// Accept an exported data key and re-wrap it under this host's key.
    pub fn import_secret_key(&self, sealed: &str, export: &Key, wrapping: &Key) -> Result<()> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let store = self.secret_store();
        ensure!(
            !store.join("key.json").exists(),
            "this repository already stores secrets"
        );
        let data = unwrap_key(export, sealed)?;
        fs::create_dir_all(store.join("data"))?;
        self.install(&data, wrapping)
    }

    /// Replace the protected paths. Changing them needs no key, so a host can
    /// expose it to secret access without holding any secret contents. A path
    /// that still stores a secret cannot be unprotected, and a path that an
    /// advertised reference already tracks cannot be protected.
    pub fn set_secret_rules(&self, expected: u64, rules: &SecretRules) -> Result<u64> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let mut index = self.index()?;
        if index.rules_generation != expected {
            return Err(Conflict.into());
        }
        let text = rules.text();
        if text == index.rules {
            return Ok(index.rules_generation);
        }
        for path in index.entries.keys() {
            ensure!(
                rules.protects(path),
                "{path} still holds a secret; forget it before unprotecting it"
            );
        }
        for id in self.roots()? {
            let root = self.store.revision(id)?.root;
            for rule in rules.paths() {
                ensure!(
                    self.store.locate(root, rule)?.is_none(),
                    "{rule} is already tracked content; remove and commit it before protecting it"
                );
            }
        }
        index.rules = text;
        index.rules_generation += 1;
        atomic_json(&self.secret_store().join("index.json"), &index)?;
        Ok(index.rules_generation)
    }

    /// Replace the wrapping key, as when a host rotates its own key material.
    pub fn rewrap_secrets(&self, old: &Key, new: &Key) -> Result<()> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let data = self.data_key(old)?;
        self.install(&data, new)
    }
}

/// Read the secret index, or an empty one when the store has never been written.
fn read_index(store: &Path) -> Result<SecretIndex> {
    match fs::File::open(store.join("index.json")) {
        Ok(file) => {
            let index: SecretIndex = serde_json::from_reader(file)?;
            ensure!(
                index.version == SECRETS_VERSION,
                "unsupported secret store version"
            );
            Ok(index)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(SecretIndex::default()),
        Err(e) => Err(e.into()),
    }
}

#[derive(Clone)]
pub struct Secrets {
    root: PathBuf,
    data: Key,
}

impl Secrets {
    fn store(&self) -> PathBuf {
        self.root.join("secrets")
    }

    fn blob(&self, name: &str) -> PathBuf {
        self.store().join("data").join(&name[..3]).join(&name[3..])
    }

    fn index(&self) -> Result<SecretIndex> {
        read_index(&self.store())
    }

    fn save(&self, index: &SecretIndex) -> Result<()> {
        atomic_json(&self.store().join("index.json"), index)
    }

    pub fn list(&self) -> Result<SecretIndex> {
        self.index()
    }

    /// The plaintext of one secret. Only ever called for an authorized reader.
    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        valid_path(path)?;
        let index = self.index()?;
        let record = index.entries.get(path).context("unknown secret")?;
        let sealed = read_bounded(
            fs::File::open(self.blob(&record.blob))
                .with_context(|| format!("missing secret payload for {path}"))?,
            MAX_SECRET + 64,
        )?;
        let plain = open(
            &self.data,
            &payload_context(path, record.generation),
            &sealed,
        )?;
        ensure!(
            plain.len() as u64 == record.size,
            "stored secret size mismatch"
        );
        Ok(plain)
    }

    /// Store a new version of one secret. `expected` is the generation the
    /// writer last saw, or None for a secret that does not exist yet, so a
    /// competing change is refused instead of silently overwritten. Quota
    /// reservation runs inside the writer lock before the payload is written.
    pub fn write(
        &self,
        path: &str,
        expected: Option<u64>,
        plaintext: &[u8],
        author: &str,
        reserve: impl FnOnce(u64) -> Result<()>,
    ) -> Result<SecretRecord> {
        valid_path(path)?;
        ensure!(
            path != SECRETS_FILE,
            "change {SECRETS_FILE} through the secret rules instead"
        );
        ensure!(
            plaintext.len() <= MAX_SECRET,
            "secret exceeds its size limit"
        );
        ensure!(
            !author.trim().is_empty()
                && author.len() <= 256
                && !author.chars().any(char::is_control),
            "invalid secret author"
        );
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let mut index = self.index()?;
        ensure!(
            index.rules()?.protects(path),
            "{path} is not a protected path"
        );
        let previous = index.entries.get(path).cloned();
        if previous.as_ref().map(|record| record.generation) != expected {
            return Err(Conflict.into());
        }
        ensure!(
            previous.is_some() || index.entries.len() < MAX_SECRETS,
            "secret limit reached"
        );
        let generation = index.generation + 1;
        reserve(plaintext.len() as u64)?;
        let name = blob_name();
        let sealed = seal(&self.data, &payload_context(path, generation), plaintext)?;
        self.publish(&name, &sealed)?;
        let record = SecretRecord {
            blob: name,
            size: plaintext.len() as u64,
            generation,
            modified: now(),
            author: author.into(),
        };
        index.generation = generation;
        index.entries.insert(path.into(), record.clone());
        self.save(&index)?;
        if let Some(previous) = previous {
            let _ = fs::remove_file(self.blob(&previous.blob));
        }
        Ok(record)
    }

    /// Remove one secret from the repository.
    pub fn remove(&self, path: &str, expected: u64) -> Result<()> {
        valid_path(path)?;
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let mut index = self.index()?;
        let record = index.entries.get(path).context("unknown secret")?.clone();
        if record.generation != expected {
            return Err(Conflict.into());
        }
        index.generation += 1;
        index.entries.remove(path);
        self.save(&index)?;
        let _ = fs::remove_file(self.blob(&record.blob));
        Ok(())
    }

    /// Delete sealed payloads the index no longer references.
    pub fn collect(&self) -> Result<usize> {
        let _lock = disk_lock(&self.root.join("writer.lock"))?;
        let live: HashSet<_> = self
            .index()?
            .entries
            .into_values()
            .map(|record| record.blob)
            .collect();
        let data = self.store().join("data");
        let mut removed = 0;
        let shards = match fs::read_dir(&data) {
            Ok(shards) => shards,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        for shard in shards {
            let shard = shard?;
            let prefix = shard.file_name();
            let Some(prefix) = prefix.to_str().filter(|name| name.len() == 3) else {
                continue;
            };
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path())? {
                let entry = entry?;
                if let Some(rest) = entry.file_name().to_str()
                    && entry.file_type()?.is_file()
                    && !live.contains(&format!("{prefix}{rest}"))
                {
                    fs::remove_file(entry.path())?;
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    fn publish(&self, name: &str, sealed: &[u8]) -> Result<()> {
        let path = self.blob(name);
        let parent = path.parent().context("missing secret shard")?;
        match fs::create_dir(parent) {
            Ok(()) => sync_directory(&self.store().join("data"))?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(sealed)?;
        temp.as_file().sync_all()?;
        temp.persist(&path)?;
        sync_directory(parent)
    }
}
