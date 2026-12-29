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
- Where your people in Find My are, live, with Apple Maps
- Pictures and voice messages in a format any browser plays
- One WebSocket for everything that happens, and signed webhooks

The whole protocol is in [docs/spec.md](docs/spec.md), with what works today and what is planned.
[`petrel-proto`](crates/proto) has it as Rust types.

## Install

Petrel needs macOS 27 on an Apple silicon Mac that is signed in to Messages.

```sh
curl -fL https://github.com/FormalStudio/petrel/releases/latest/download/Petrel-arm64.zip -o /tmp/Petrel.zip
ditto -xk /tmp/Petrel.zip /Applications
sudo /Applications/Petrel.app/Contents/MacOS/petrel link setup
```

Then let it start when you log in, and again whenever it stops:

```sh
mkdir -p ~/Library/LaunchAgents && cd ~/Library/LaunchAgents
curl -fLO https://raw.githubusercontent.com/FormalStudio/petrel/main/packaging/studio.formal.petrel.plist
launchctl bootstrap gui/$(id -u) studio.formal.petrel.plist
```

In System Settings, Privacy & Security, give Petrel Full Disk Access, to read your messages. Then open Messages:
macOS asks whether Petrel may control it, to send them. Petrel waits with that question until your desktop is
the one on the display. To react and edit too, add Petrel under System & App Protection Override and choose
Messages (before macOS 27.3 that list is called Accessibility). For locations, choose Find My there as well, and
open Find My once to go through its first questions.

Now connect a client:

```sh
/Applications/Petrel.app/Contents/MacOS/petrel pair
```

It prints a link that holds the address, the certificate's fingerprint and the token. Treat it like a
password.

## Share a Mac

Install the app once. Each person signs in to Messages in their own macOS account, loads the
LaunchAgent there and grants permissions with their desktop on screen. Run `link setup` only
once per Mac. Use Fast User Switching to keep both sessions logged in.

Start the existing user’s server first. Petrel tries port 7337, then 7338 and so on through 7368.
Each account remembers its port and tries it first next time. Run `/Applications/Petrel.app/Contents/MacOS/petrel pair` in each account
after starting the server. If another program takes a saved port, Petrel chooses a new one and
you’ll need a fresh pairing link for that account.

To keep a fixed port, put this line in that user’s `~/Library/Application Support/Petrel/config.toml`
and restart Petrel. With an explicit address, Petrel reports a conflict instead of switching ports.

```toml
listen = "[::]:7338"
```

On Linux, [Messages](https://github.com/FormalStudio/messages) accepts the pairing link as its
server address. See the [Omarchy setup](https://github.com/FormalStudio/omarchy-packages#messages-and-petrel).

## Licence

[MIT](LICENSE)
