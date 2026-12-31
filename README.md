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
bin/dev up      # Postgres, Postfix, Rspamd, and stand-ins for S3 and other mail servers
bin/dev smoke   # check each part works
bin/dev serve   # the server, at https://posthouse.localhost through your Caddy
bin/dev admin   # its admin pages, at http://localhost:8091
cargo test --workspace

bin/build-bridge # the engine as an XCFramework, for the apps
cd apple && xcodegen && open Posthouse.xcodeproj
```

To build the Mac app to use, not to work on, run `bin/build-mac`. It builds the
engine and a Release build of the app, and says where the app is. `--open` opens
it too. To update the app, pull and run that again. If the app is running, it is quit
once the new one is built, and opened again.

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

### Testing the apps

```sh
cd apple/Shared && swift test   # the shared Swift code, with a fake engine
bin/test-mac-vm                 # the Mac app's view tests, in a Tart guest
```

The Mac app's view tests (`apple/MacTests`) build into a test bundle with no
host app. They draw the views offscreen, so they never launch Posthouse, show
a window or read the Keychain. The few that need a real window run only in the
guest. You can also run the others on your own Mac, in Xcode or with
`xcodebuild test -scheme Posthouse -only-testing:PosthouseMacTests`.

They include snapshots of the Thread list's rows and of the reader, compared
with pictures in `apple/MacTests/__Snapshots__`. The comparison allows only a tiny difference. Text draws a little differently
from one macOS to the next, so:

- The pictures are recorded on macOS 27, the `snapshotMacOS` in
  `ThreadRowViewTests.swift`.
- CI runs on macOS 27 too, so it compares them. If its runner's macOS changes, it
  skips them, and every other test still runs there.
- On any other macOS, outside CI, the snapshot tests fail and say what to
  do, so an upgrade can't quietly stop them.
- `bin/test-mac-vm` runs the view tests in a throwaway [Tart](https://tart.run)
  guest on macOS 27, cloned from
  `ghcr.io/cirruslabs/macos-golden-gate-xcode:27.2` (or `VM_BASE`), whose Xcode
  must match yours. Nothing draws on your screen, and the guest is deleted
  after. Results go to `apple/DerivedData/TestVM/`.
- After a change meant to alter how a row or the reader looks, run `bin/test-mac-vm
  --record` to record the pictures afresh, look at them, and commit them. When
  moving to a new macOS, record them on it and update `snapshotMacOS`.

## Licence

[FSL-1.1-ALv2](LICENSE.md): use, change and self-host the code for anything
except a competing service. Each release becomes Apache 2.0 two years after it
is published.
