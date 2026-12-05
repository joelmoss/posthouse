# Posthouse

Email for your own domain, with native apps. Posthouse runs its own mail
servers, which receive, store and send mail, and fast, offline-first apps for
Mac and iPhone that sit on one shared Rust engine.

Work in progress: nothing here is usable yet.

## Layout

| Path | What |
| --- | --- |
| `crates/` | Rust: `protocol` and `mime` (shared, no I/O), `engine` (the apps' core), `server` (API, website, workers) |
| `apple/` | The Mac app, and later the iPhone app, on a shared Swift package |
| `edge/` | Postfix and Rspamd config |
| `infra/` | Deployment, monitoring and the local stack |
| `GLOSSARY.md` | [The words we use](GLOSSARY.md), and the ones we avoid |
| `docs/` | The [architecture](docs/architecture.md), the [build plan](docs/build-plan.md), [decision records](docs/adr/) and specs |

## Running it locally

You need Docker, Rust (the version in `rust-toolchain.toml` installs itself),
[Caddy](https://caddyserver.com) running with its admin API on port 2019 and
its local certificate authority trusted (`caddy trust`), and, for the Mac app,
a Mac with Apple silicon, Xcode and
[XcodeGen](https://github.com/yonaskolb/XcodeGen).

```sh
bin/dev up      # Postgres, Postfix, Rspamd and an S3 stand-in
bin/dev smoke   # check each part works
bin/dev serve   # the server, at https://posthouse.localhost through your Caddy
cargo test --workspace

bin/build-bridge # the engine as an XCFramework, for the apps
cd apple && xcodegen && open Posthouse.xcodeproj
```

The Mac app is signed with Posthouse's Apple Developer team, so building it
needs Xcode signed in to an Apple ID on that team. The first build makes the
provisioning profile: in Xcode, or with `xcodebuild -allowProvisioningUpdates
-allowProvisioningDeviceRegistration`. Run the app from Xcode's own build
folder: the system skips associated domains for an app in a temporary folder.

For the app's passkeys to work against `https://posthouse.localhost`, turn on
associated domains' developer mode once, so the Mac fetches the domain's
`apple-app-site-association` straight from your server:

```sh
sudo swcutil developer-mode -e true
```

`bin/dev` with no arguments lists every command.

## Licence

[FSL-1.1-ALv2](LICENSE.md): use, change and self-host the code for anything
except a competing service. Each release becomes Apache 2.0 two years after it
is published.
