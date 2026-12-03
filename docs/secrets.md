
# Repository secrets

A repository often needs files that every authorized developer must have and
nobody else may see: service credentials, signing keys, deployment
configuration. Committing them makes them permanent, readable by every reader of
the history, and impossible to revoke. Skald stores them separately instead.

A `.skaldsecrets` file names the protected files and directories. Their contents
live in a `secrets` directory inside the hosted repository, beside the object
store, and never enter the commit graph. They synchronize during clone, fetch,
pull, and push for accounts the server says have secret access, and they appear
at their own paths in the working directory. Secrets are repository-scoped, not
branch-scoped or commit-scoped, so switching branches or revisions leaves them
untouched. The server decides who has secret access, so each hosting
implementation can apply its own policy without changing the format.

## Protected paths

`.skaldsecrets` is repository-scoped data in the secret store, not a tracked
object. It synchronizes like a secret and appears in the root of the working
directory. Because it is not part of any revision, branches cannot disagree
about what is protected, and only an account with secret access can change it.

Each line is one root-relative path using forward slashes. Blank lines and lines
beginning with `#` are ignored. A path protects itself and everything beneath it.
There are no glob patterns and no negations, so a rule can never capture a file
by accident. Paths follow the same portability rules as tracked paths. A
repository holds at most 1,024 rules and 4,096 secrets, and each secret is at
most 8 MiB.

~~~text
# Service credentials and signing material
.env
Config/Secrets
Build/Keys/release.keystore
~~~

Protected paths and tracked content are disjoint namespaces. A reference update
that publishes a revision storing a file at a protected path is refused, as is
one that stores `.skaldsecrets` itself. A path that an advertised reference
already tracks cannot be protected until it is removed and committed, and a path
that still stores a secret cannot be unprotected until that secret is forgotten.
Together these keep a secret from being shadowed, replaced, or leaked into
history by anyone, with or without secret access.

## Storage and encryption

| Path | Contents |
| --- | --- |
| secrets/key.json | The repository's 32-byte data key, sealed under the host's wrapping key. |
| secrets/index.json | Version, generation counters, the `.skaldsecrets` text, and one record per secret with its payload name, size, generation, modification time, and author. |
| secrets/data/PPP/REST | Sealed payloads, named by a random 256-bit identifier with the first three characters in PPP. |

Payloads are sealed with XChaCha20-Poly1305 under the repository's data key,
using a fresh random nonce and additional data binding the secret's path and
generation. A payload therefore cannot be moved to another path or replayed as an
earlier version. Payload names are random rather than content-derived, so equal
secrets are indistinguishable on disk. The index holds no secret contents, which
lets a host enforce protected paths and report storage without any key.

Every mutation takes the repository writer lock and replaces `index.json` by
atomic file replacement, so a secret write is serialized against reference
updates and against other secret writes. A new payload is written and synced
before the index names it, and the replaced payload is removed afterwards, so an
interruption leaves an unreferenced payload that collection reclaims rather than
an index entry with no payload.

## Keys and portability

The host supplies a wrapping key and never needs the plaintext secrets. Each
repository has its own randomly generated data key, stored wrapped inside the
repository, so the sealed payloads and the key that opens them travel together.
A repository can be exported to another installation by sealing just that one
data key under a separate export key, which leaves the source installation's
wrapping key behind. The destination re-wraps it under its own. A host can also
rotate its wrapping key without rewriting any payload.

## Secret access

Secret access is the server's decision and is independent of read, write, and
management permission. A reader with secret access receives secret contents; a
reader without it receives the repository and never learns that the contents
exist beyond the protected paths themselves. Writing a secret or changing the
protected paths additionally requires write access.

An account without secret access cannot read, overwrite, delete, or replace a
secret, cannot change `.skaldsecrets`, and cannot publish ordinary files at
protected paths. A client that finds a host without a secret store, or an
account without secret access, carries on without secret contents instead of
failing.

## Synchronization

Clone, fetch, and pull take the remote's secrets. Push also publishes local
changes. `skald secrets sync` does both without touching references. The working
copy records, for each secret, the content hash it last wrote or published and
the generation it saw, so it can tell a local change from a remote one.

| State | Meaning |
| --- | --- |
| synced | The working file matches the last synchronization. |
| modified | The working file changed here. The next push publishes it. |
| new | A file sits at a protected path that the repository does not store yet. |
| missing | A previously synchronized secret is absent from the working directory. The next synchronization writes it back. |
| conflict | The secret changed here and in the repository. Nothing was replaced. |
| blocked | Tracked content occupies the path, so the secret cannot be materialized. |
| unavailable | The remote stores no secrets, or this account has no secret access. |

Secrets are never merged. A secret changed on both sides is reported and the
working file is left exactly as it is; settle it with
`skald secrets resolve PATH --keep-local` or `--keep-remote`. A publish carries
the generation the writer last saw, so a competing change is refused instead of
overwritten.

A missing working file is never treated as a deletion. It is reported as
`missing`, the repository keeps the secret, and the next synchronization writes
the file back, so an unplugged drive or a deleted file cannot remove a secret for
everyone. Removing a secret is explicit:
`skald secrets forget PATH` deletes it from the repository and from the working
directory. A secret that the repository no longer stores is removed locally when
the working file still matches the last synchronization, and kept otherwise.

## Working with secrets

~~~sh
skald secrets protect .env Config/Secrets
skald secrets list
skald push
skald secrets sync
skald secrets resolve .env --keep-remote
skald secrets unprotect Config/Secrets
skald secrets forget .env
~~~

Protected paths never appear as staged, unstaged, untracked, or conflicted
working files, so `skald add .` never stages one and `skald status` lists them
separately. Checkout, restore, merge, and workspace changes do not read or write
them, and garbage collection ignores them because they are not objects. `skald
status` reports a protected path only when it is not synchronized.
