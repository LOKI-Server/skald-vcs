use skald_vcs_core::client::Repository;
use skald_vcs_core::secrets::{Key, SECRETS_FILE, SecretRules};
use skald_vcs_core::server::{Conflict, Hosted};
use skald_vcs_core::{Entry, Kind, Revision, Settings, Snapshot, canonical, now, protocol::Update};
use std::{fs, path::Path};

/// A hosted repository with an empty secret store and its wrapping key.
fn hosted(root: &Path) -> (Hosted, Key) {
    let host = Hosted::create(root, "main").unwrap();
    let wrapping = Key::random();
    host.create_secrets(&wrapping).unwrap();
    (host, wrapping)
}

/// Publish one revision that stores `path`, as a push would.
fn publish(host: &Hosted, path: &str, contents: &[u8]) -> anyhow::Result<()> {
    let file = host.store().write_file(contents)?;
    let root = host.store().write_snapshot(&Snapshot::from([(
        path.to_owned(),
        Entry {
            id: file,
            executable: false,
        },
    )]))?;
    let revision = host.store().put(
        Kind::Revision,
        &canonical(&Revision {
            parents: vec![],
            root,
            author: "Developer".into(),
            timestamp: now(),
            message: format!("add {path}"),
        })?,
    )?;
    host.update(
        false,
        "main",
        Update {
            expected: None,
            target: Some(revision),
        },
    )
}

#[test]
fn sealed_secrets_round_trip_and_reject_a_wrong_key() {
    let dir = tempfile::tempdir().unwrap();
    let (host, wrapping) = hosted(&dir.path().join("remote"));
    assert!(host.has_secrets());
    host.set_secret_rules(0, &SecretRules::parse("Config\n.env\n").unwrap())
        .unwrap();
    let secrets = host.secrets(&wrapping).unwrap();

    let mut reserved = 0u64;
    let record = secrets
        .write(".env", None, b"TOKEN=hunter2", "Developer", |size| {
            reserved = size;
            Ok(())
        })
        .unwrap();
    assert_eq!(reserved, 13);
    assert_eq!(record.generation, 1);
    assert_eq!(record.size, 13);
    assert_eq!(secrets.read(".env").unwrap(), b"TOKEN=hunter2");
    assert_eq!(host.secret_bytes().unwrap(), 13);

    // The payload on disk reveals neither the contents nor the path.
    let blob = host.secret_index().unwrap().entries[".env"].blob.clone();
    let stored = fs::read(
        dir.path()
            .join("remote/secrets/data")
            .join(&blob[..3])
            .join(&blob[3..]),
    )
    .unwrap();
    assert!(!stored.windows(6).any(|window| window == b"hunter"));

    // A different wrapping key cannot reach the data key.
    assert!(host.secrets(&Key::random()).is_err());

    // A payload moved to another path no longer opens.
    secrets
        .write("Config/aws.json", None, b"id", "Developer", |_| Ok(()))
        .unwrap();
    let mut index = host.secret_index().unwrap();
    let moved = index.entries["Config/aws.json"].blob.clone();
    index.entries.get_mut(".env").unwrap().blob = moved;
    skald_vcs_core::atomic_json(&dir.path().join("remote/secrets/index.json"), &index).unwrap();
    assert!(secrets.read(".env").is_err());
}

#[test]
fn a_stale_generation_loses_and_leaves_the_stored_secret() {
    let dir = tempfile::tempdir().unwrap();
    let (host, wrapping) = hosted(&dir.path().join("remote"));
    host.set_secret_rules(0, &SecretRules::parse(".env\n").unwrap())
        .unwrap();
    let secrets = host.secrets(&wrapping).unwrap();
    let first = secrets
        .write(".env", None, b"first", "Developer", |_| Ok(()))
        .unwrap();

    for stale in [None, Some(first.generation + 7)] {
        let error = secrets
            .write(".env", stale, b"second", "Developer", |_| Ok(()))
            .unwrap_err();
        assert!(error.is::<Conflict>(), "{error}");
    }
    assert_eq!(secrets.read(".env").unwrap(), b"first");

    let second = secrets
        .write(
            ".env",
            Some(first.generation),
            b"second",
            "Developer",
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(secrets.read(".env").unwrap(), b"second");
    assert!(
        secrets
            .remove(".env", first.generation)
            .unwrap_err()
            .is::<Conflict>()
    );
    assert!(
        host.set_secret_rules(0, &SecretRules::default())
            .unwrap_err()
            .is::<Conflict>()
    );

    // A refused quota reservation stores nothing and advances no generation.
    let refused = secrets.write(
        ".env",
        Some(second.generation),
        b"third",
        "Developer",
        |_| anyhow::bail!("quota reached"),
    );
    assert!(refused.is_err());
    assert_eq!(secrets.read(".env").unwrap(), b"second");
    assert_eq!(
        host.secret_index().unwrap().entries[".env"].generation,
        second.generation
    );
}

#[test]
fn forgetting_a_secret_removes_its_payload_and_frees_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let (host, wrapping) = hosted(&dir.path().join("remote"));
    host.set_secret_rules(0, &SecretRules::parse("Config\n").unwrap())
        .unwrap();
    let secrets = host.secrets(&wrapping).unwrap();
    let record = secrets
        .write("Config/aws.json", None, b"id", "Developer", |_| Ok(()))
        .unwrap();
    let blob = dir
        .path()
        .join("remote/secrets/data")
        .join(&record.blob[..3])
        .join(&record.blob[3..]);
    assert!(blob.is_file());

    // A path that still stores a secret cannot be unprotected.
    let error = host
        .set_secret_rules(1, &SecretRules::default())
        .unwrap_err();
    assert!(error.to_string().contains("forget it"), "{error}");

    secrets
        .remove("Config/aws.json", record.generation)
        .unwrap();
    assert!(!blob.exists());
    assert!(host.secret_index().unwrap().entries.is_empty());
    host.set_secret_rules(1, &SecretRules::default()).unwrap();
    assert!(host.secret_rules().unwrap().is_empty());
    assert_eq!(host.secret_bytes().unwrap(), 0);

    // Collection reclaims a payload the index no longer names.
    let secrets = host.secrets(&wrapping).unwrap();
    host.set_secret_rules(2, &SecretRules::parse(".env\n").unwrap())
        .unwrap();
    let record = secrets
        .write(".env", None, b"token", "Developer", |_| Ok(()))
        .unwrap();
    assert_eq!(secrets.collect().unwrap(), 0);
    let mut index = host.secret_index().unwrap();
    index.entries.remove(".env");
    skald_vcs_core::atomic_json(&dir.path().join("remote/secrets/index.json"), &index).unwrap();
    assert_eq!(secrets.collect().unwrap(), 1);
    assert!(
        !dir.path()
            .join("remote/secrets/data")
            .join(&record.blob[..3])
            .join(&record.blob[3..])
            .exists()
    );
}

#[test]
fn a_revision_storing_a_protected_path_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (host, _) = hosted(&dir.path().join("remote"));
    host.set_secret_rules(0, &SecretRules::parse("Config\n").unwrap())
        .unwrap();

    for path in ["Config/aws.json", SECRETS_FILE] {
        let error = publish(&host, path, b"contents").unwrap_err();
        assert!(error.to_string().contains("protected path"), "{error}");
    }
    assert!(host.refs().unwrap().branches.is_empty());
    publish(&host, "source/main.rs", b"fn main() {}").unwrap();

    // A path an advertised reference already tracks cannot be protected.
    let error = host
        .set_secret_rules(1, &SecretRules::parse("Config\nsource/main.rs\n").unwrap())
        .unwrap_err();
    assert!(error.to_string().contains("already tracked"), "{error}");

    // A repository without a secret store keeps its old behaviour.
    let plain = Hosted::create(&dir.path().join("plain"), "main").unwrap();
    assert!(!plain.has_secrets());
    assert!(plain.secret_rules().unwrap().is_empty());
    publish(&plain, SECRETS_FILE, b"Config\n").unwrap();
}

#[test]
fn an_exported_repository_key_opens_its_secrets_on_another_server() {
    let dir = tempfile::tempdir().unwrap();
    let (host, wrapping) = hosted(&dir.path().join("first"));
    host.set_secret_rules(0, &SecretRules::parse(".env\n").unwrap())
        .unwrap();
    host.secrets(&wrapping)
        .unwrap()
        .write(".env", None, b"TOKEN=moving", "Developer", |_| Ok(()))
        .unwrap();

    // The repository travels with its own key sealed under an export
    // passphrase. The source installation's wrapping key stays behind.
    let export = Key::derive("skald secret export v1", b"a generated passphrase");
    let sealed = host.export_secret_key(&wrapping, &export).unwrap();

    let elsewhere = Key::random();
    let other = Hosted::create(&dir.path().join("second"), "main").unwrap();
    copy_tree(
        &dir.path().join("first/secrets/index.json"),
        &dir.path().join("second/secrets/index.json"),
    );
    copy_tree(
        &dir.path().join("first/secrets/data"),
        &dir.path().join("second/secrets/data"),
    );
    other
        .import_secret_key(&sealed, &export, &elsewhere)
        .unwrap();
    assert_eq!(
        other.secrets(&elsewhere).unwrap().read(".env").unwrap(),
        b"TOKEN=moving"
    );
    assert_eq!(other.secret_rules().unwrap().text(), ".env\n");
    assert!(other.secrets(&wrapping).is_err());
    assert!(
        other
            .import_secret_key(&sealed, &export, &elsewhere)
            .is_err()
    );

    // A wrong passphrase is refused, and a host can rotate its own key.
    let wrong = Key::derive("skald secret export v1", b"guess");
    assert!(
        Hosted::create(&dir.path().join("third"), "main")
            .unwrap()
            .import_secret_key(&sealed, &wrong, &elsewhere)
            .is_err()
    );
    let rotated = Key::random();
    other.rewrap_secrets(&elsewhere, &rotated).unwrap();
    assert!(other.secrets(&elsewhere).is_err());
    assert_eq!(
        other.secrets(&rotated).unwrap().read(".env").unwrap(),
        b"TOKEN=moving"
    );
}

fn copy_tree(source: &Path, destination: &Path) {
    if source.is_dir() {
        fs::create_dir_all(destination).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            copy_tree(&entry.path(), &destination.join(entry.file_name()));
        }
    } else {
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::copy(source, destination).unwrap();
    }
}

/// A working copy learns its protected paths from its remote. Record them
/// directly so working-tree behaviour can be checked without a server.
fn protect(repo: &Repository, rules: &str) {
    let path = repo.root().join(".skald/state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["secret_view"] = serde_json::json!({"rules": rules, "generation": 1});
    skald_vcs_core::atomic_json(&path, &state).unwrap();
    fs::write(repo.root().join(SECRETS_FILE), rules).unwrap();
}

#[test]
fn secret_files_are_not_working_files_and_survive_branch_changes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::init(dir.path(), Settings::default()).unwrap();
    fs::write(dir.path().join("readme.txt"), b"first").unwrap();
    repo.stage(&[".".into()]).unwrap();
    let base = repo.commit("Developer", "initial").unwrap().to_string();
    protect(&repo, "Config\n.env\n");

    fs::create_dir_all(dir.path().join("Config")).unwrap();
    fs::write(dir.path().join("Config/aws.json"), b"{}").unwrap();
    fs::write(dir.path().join(".env"), b"TOKEN=1").unwrap();

    // Secrets are invisible to staging, status and diffs.
    let status = repo.status().unwrap();
    assert!(status.staged.is_empty(), "{:?}", status.staged);
    assert!(status.unstaged.is_empty(), "{:?}", status.unstaged);
    assert_eq!(status.secrets.get(".env").copied(), Some("new"));
    assert_eq!(status.secrets.get("Config/aws.json").copied(), Some("new"));
    assert!(repo.diff(None, None, false).unwrap().is_empty());
    let refused = repo.stage(&[".env".into()]).unwrap_err();
    assert!(refused.to_string().contains("protected path"), "{refused}");
    repo.stage(&[".".into()]).unwrap();
    assert!(repo.status().unwrap().staged.is_empty());

    // Branch and revision changes leave them exactly as they are.
    repo.branch("other", None).unwrap();
    repo.checkout("other", false).unwrap();
    fs::write(dir.path().join("readme.txt"), b"second").unwrap();
    repo.stage(&[".".into()]).unwrap();
    repo.commit("Developer", "second").unwrap();
    repo.checkout("main", false).unwrap();
    repo.checkout(&base, true).unwrap();
    assert_eq!(fs::read(dir.path().join(".env")).unwrap(), b"TOKEN=1");
    assert_eq!(fs::read(dir.path().join("Config/aws.json")).unwrap(), b"{}");
    assert_eq!(
        fs::read_to_string(dir.path().join(SECRETS_FILE)).unwrap(),
        "Config\n.env\n"
    );

    // Listing reports them without a network, and verify ignores them.
    let listed = repo.secrets().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|file| file.state == "new"));
    repo.verify().unwrap();
    repo.gc(std::time::Duration::ZERO).unwrap();
    assert_eq!(fs::read(dir.path().join(".env")).unwrap(), b"TOKEN=1");
}
