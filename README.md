<p align="center">
  <img src="assets/icon-256.png" alt="S3 Surfer icon" width="128" height="128">
</p>

<h1 align="center">S3 Surfer</h1>

A fast, native desktop browser for S3-compatible object storage — AWS S3, MinIO, Ceph, Wasabi and anything else that speaks the S3 API.

![S3 Surfer](docs/screenshot.png)

## Features

- **Multiple connections** — save profiles for different endpoints and switch between them from the sidebar.
- **Browse like a file manager** — buckets in the sidebar, breadcrumb address bar you can also type into, back/forward/up history and an instant filter for the current folder.
- **Upload and download** — files or whole folders, with a confirmation before anything is overwritten.
- **Object operations** — rename, delete, create folders, copy keys, view properties and open files directly.
- **Presigned URLs** — generate shareable links with a chosen expiry.
- **Self-signed TLS friendly** — verify against system roots, a custom CA file, or turn verification off for internal endpoints.
- **Light, dark or system theme** in a custom borderless window.
- **Signed self-updates** — checks GitHub releases and only installs builds whose Ed25519 signature matches the key baked into the app.

## Download

Grab `s3surfer-windows-x86_64.exe` from the [latest release](https://github.com/taufiqmaulana/s3-surfer/releases/latest). It is a single portable executable — no installer needed.

## Usage

On first launch open **Manage connections** and add a profile with:

| Field       | Example                  |
| ----------- | ------------------------ |
| URL         | `https://s3.example.com` |
| Access key  | your access key          |
| Secret key  | your secret key          |
| Bucket      | optional default bucket  |
| Region      | `us-east-1`              |
| Verify SSL  | `true`, `false`, or a path to a CA file |

### Predefined buckets

Many credentials are not allowed to list buckets. Under **Predefined buckets** in the connection manager you can add buckets that always appear in the sidebar, each with an optional **alias** (shown instead of the bucket name) and **description** (shown on hover). Predefined buckets come first, in the order you entered them, followed by any other buckets the server lists. In `connections.ini` each one is a line of the form:

```ini
S3_PREDEFINED_BUCKET=bucket-name|Alias|Description
```

Profiles are stored in `connections.ini` next to the executable. An existing `.env` with `S3_URL`, `S3_ACCESS_KEY`, `S3_SECRET_KEY`, `S3_BUCKET`, `S3_REGION` and `S3_VERIFY_SSL` is imported automatically as a profile named `default`.

### Keyboard shortcuts

| Key          | Action        |
| ------------ | ------------- |
| `Alt+Left`   | Back          |
| `Alt+Right`  | Forward       |
| `Backspace`  | Parent folder |
| `F5`         | Reload        |

## Building from source

Requires a recent stable [Rust](https://rustup.rs) toolchain (edition 2024).

```sh
cargo run              # debug build
cargo build --release  # optimized build in target/release/s3surfer.exe
cargo test
```

## Releasing

Pushing a `v*` tag that matches the version in `Cargo.toml` runs the release workflow, which builds, signs and attaches the executable to a **draft** GitHub release. Publishing the draft makes it visible to the in-app updater.
