# Bundled runtime resources

## `swarm-remote` (remote-SSH helper)

`tauri.conf.json` → `bundle.resources` ships a static-musl `swarm-remote`
binary here so packaged builds can bootstrap a remote server (the app uploads
it over the SSH ControlMaster connection and SHA-256-verifies it before exec).
At runtime `remote_manager::resolve_helper()` resolves it via
`app.path().resolve("swarm-remote", BaseDirectory::Resource)`.

**The binary is a build artifact and is intentionally not committed.**

### Release CI (automated)

`.github/workflows/release.yml` handles this automatically: a `build-helper`
job runs `cross build` on ubuntu-latest and uploads the result as a workflow
artifact (`swarm-remote-helper`); every platform `build` job then downloads it
and copies it into this directory before `tauri build` runs. No manual steps
are needed for tagged releases.

### Local / manual builds

Copy the cross-compiled musl helper into this directory before `tauri build`:

```sh
# Build the static-musl helper (libgit2 vendored — no system libgit2 on a bare server):
cross build --manifest-path crates/swarm-remote/Cargo.toml \
  --target x86_64-unknown-linux-musl --release --features vendored-libgit2
# Or, for a transport-only (no-git) helper that needs no C toolchain:
#   cargo build --manifest-path crates/swarm-remote/Cargo.toml \
#     --no-default-features --target x86_64-unknown-linux-musl --release

cp crates/swarm-remote/target/x86_64-unknown-linux-musl/release/swarm-remote \
   src-tauri/resources/swarm-remote
```

The helper filename carries the RPC protocol version on the remote side, so a
protocol bump forces a re-upload. Linux x86_64 servers only.
