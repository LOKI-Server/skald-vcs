
# Skald 0.3

Named for the Old Norse court poets, Skald is an offline-first version control system written in Rust. It stores revisions and directory snapshots by content, uses content-defined BLAKE3 chunks for all files, and compresses useful chunks with Zstandard. Binary assets and source code use the same storage and synchronization workflow.

| Crate | API |
| --- | --- |
| skald-vcs-core | Object model, hashing, storage, verification, and protocol types |
| skald-vcs-core, `client` feature | Working copies, index, history, merge, and HTTPS synchronization in `skald_vcs_core::client` |
| skald-vcs-core, `server` feature | Hosted repositories, atomic references, quota hooks, advisory locks, and secrets in `skald_vcs_core::server` |
| skald-vcs-ffi | C ABI built as a shared library and a static library |
| skald-vcs-cli | The skald command-line client |

## Install

Use a native release for your architecture when available. Put skald on your PATH. The SDK archive also contains the generated header, library, examples, and license. See the [native SDK guide](docs/native.md).

To build from source, install a current stable Rust toolchain and a native C toolchain. Run these commands from this workspace.

~~~sh
cargo build --workspace --release --locked
cargo install --path crates/cli --locked
cargo test --workspace --all-features --locked
~~~

Rust applications depend on skald-vcs-core and turn on the parts they need:

~~~toml
skald-vcs-core = { version = "0.3", features = ["client"] }
~~~

## Local workflow

~~~sh
skald init
skald add .
skald commit --author "Dev Name" -m "Add project assets"
skald branch development
skald switch development
skald status
skald log
skald diff --staged
skald verify
~~~

See the [CLI reference](docs/cli.md), [repository format](docs/format.md), [protocol reference](docs/protocol-v1.md), [secrets reference](docs/secrets.md), and [embedding guide](docs/hosting.md). See the [benchmark](docs/benchmarks.md) for measured storage and transfer comparisons. The workspace can be moved to its own repository and built independently.

A normal clone includes every advertised branch and tag with its full history. Use `skald clone URL --include Assets/Characters` to download file content selectively and `skald workspace` to change the selection later. Use UTF-8 portable paths and regular files. Symlinks, special files, submodules, and empty directories are unsupported. Merges report unresolved binary and overlapping text changes without replacing the local version of a conflicted file.

Credentials and other protected files are stored outside the commit graph. A `.skaldsecrets` file names them, the host decides who may receive them, and they synchronize with clone, fetch, pull, and push into their own paths in the working directory. Switching branches or revisions leaves them untouched. See the [secrets reference](docs/secrets.md).
