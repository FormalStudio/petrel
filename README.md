<h1 align="center">Petrel</h1>

<p align="center">Your iMessages on every device, served by your own Mac.</p>

Petrel runs on a Mac that is signed in to Messages and gives your other devices a fast, private API to it:
one Rust binary, with System Integrity Protection on.

## Messages arrive when they are sent

Many home routers quietly drop the Mac's connection to Apple when it has been idle for a while, and
messages then wait until the Mac notices. `petrel link setup` keeps that connection alive. What was held
back anyway is still announced, with how late it was.

A new row in the Mac's message database reaches a connected client in about 12 ms. A client that slept or
lost its connection picks up at the event it had last.

## What clients get

- Chats, replies, edits, tapbacks, stickers, polls, link previews, receipts and contacts with photos
- Sending text and files, now or later, and never twice
- Search through everything
- Pictures and voice messages in a format any browser plays
- One WebSocket for everything that happens, and signed webhooks

The whole protocol is in [docs/spec.md](docs/spec.md), with what works today and what is planned.
[`petrel-proto`](crates/proto) has it as Rust types.

## Install

Petrel needs macOS 27 and [Rust](https://rustup.rs).

```sh
cargo install --git https://github.com/FormalStudio/petrel petrel
sudo ~/.cargo/bin/petrel link setup
petrel serve
```

macOS asks for the permissions Petrel needs: Full Disk Access to read messages, and Automation to send
them. [`packaging/studio.formal.petrel.plist`](packaging/studio.formal.petrel.plist)
in `~/Library/LaunchAgents` starts Petrel when you log in, and again whenever it stops. Then connect a client:

```sh
petrel pair
```

It prints a link that holds the address, the certificate's fingerprint and the token. Treat it like a
password.

## Licence

[MIT](LICENSE)
