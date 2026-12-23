# Petrel: specification

Petrel is an iMessage server. It runs on a Mac that is signed in to Messages and lets other
devices read, send and act on that Mac's messages. It is one Rust binary, written from scratch.

This document is the contract. `crates/proto` is the same contract as types, and where the two
disagree the types win and this file has a bug.

## Goals

1. **System Integrity Protection stays on.** Nothing is injected into Messages, no Apple binary is
   patched, and no feature may depend on either.
2. **No message is late because of the network, and none is lost.** A message that reached Apple
   reaches the client, whatever the router does to idle connections and however old the message is.
3. **Fast.** From a row in the Mac's database to a frame on the socket in under 50 ms.
4. **As much of Messages as the Mac lets an outside program do.** A feature that is not possible is
   reported as such, with the reason. It is never faked and never silently downgraded.

Not goals: compatibility with the BlueBubbles API, running without a Mac, and more than one Apple
Account per server.

## Why messages arrive late

macOS receives iMessages over one TCP connection that a system daemon, `apsd`, keeps open to
Apple on port 5223. Many routers forget a TCP connection that has been idle for some minutes.
Neither end is told. Apple's packets are then dropped at the router, and the Mac finds out the next
time *it* sends something, when the router answers with a reset. `apsd` then reconnects in about
0.2 s and Apple delivers everything it was holding.

Left alone, `apsd` sends a ping every 600 s. Nine hours of its log on one Mac behind such a router:

| Idle time before the next packet | Connection survived | Connection was dead |
| --- | --- | --- |
| under 600 s | 58 | 0 |
| 600 s and more | 9 | 13 |

The longest silence was 1527 s, over 25 minutes in which no message could arrive.

BlueBubbles adds a second fault: it sends no event for a message whose own date is more than 30 s
in the past when its row appears. The messages the router held back are exactly those.

Two things answer this:

- **A shorter ping** keeps the connection from going idle.
- **The journal** gives every new row an event, whatever its date.

### The ping

`apsd` takes the limits of its ping from preferences. Its sandbox lets it read only its own domain and the
global one, so they go in the global one of the system:

```sh
sudo defaults write /Library/Preferences/.GlobalPreferences PCDefaultMinimumKeepAliveInterval -float 120
sudo defaults write /Library/Preferences/.GlobalPreferences PCDefaultMaximumKeepAliveInterval -float 240
sudo defaults write /Library/Preferences/.GlobalPreferences PCDefaultInitialKeepAliveInterval -float 240
```

`apsd` reads them when it starts, so it has to restart once (`petrel link setup` does all of this, and
`petrel link undo` takes it back). A ping every four minutes stays under the idle limit of the routers
we know of, and costs a few bytes. Apple documents none of this and may change it: `petrel link status`
reads the interval `apsd` really uses from its log. The server never needs root. It runs without the
setting, and `GET /v1/info` then says that the link is unprotected.

### Link health

The server runs `apsctl status`, which needs no privileges, every 15 s, and reads whether the
connection to Apple is up, since when, and to which address. Changes are pushed to clients, so
"the Mac is offline" and "nobody wrote" look different.

## Architecture

```
 Messages.app ── chat.db ──► watcher ──► journal ──► WebSocket ──► clients
      ▲                        │            ▲
      │                        ▼            │
      ├── Apple events ◄── send queue ◄── HTTP API ◄───────────────┘
      └── Accessibility ◄── driver ◄───────┘

 apsd ──► link health ──► clients
```

| Part | Job |
| --- | --- |
| `chatdb` | Reads `~/Library/Messages/chat.db`, read-only. Decodes rich text, edits, link previews |
| `watch` | Notices writes to the database and works out which rows are new or changed |
| `journal` | Petrel's own SQLite file: every event with a sequence number, sends, scheduled messages |
| `send` | Sends text and files through Apple events, the interface Messages publishes for scripts |
| `driver` | Works the Messages window through the Accessibility API, for what scripts cannot do |
| `api` | HTTP and WebSocket over TLS |
| `link` | Sets up the ping, and watches the connection to Apple |

### Watching the database

The watcher sleeps on a kernel event for `chat.db-wal` and wakes on each write, with a poll of
`PRAGMA data_version` every second in case an event is missed. On a wake it reads:

1. rows with a `ROWID` above the last one seen: new messages, whatever their date;
2. the columns that can change (delivered, read, edited, unsent, error, body length, attachment
   state) of the newest 2000 rows, and of any row whose delivered, read, edited or unsent date moved.
   A digest per row says which changed. macOS has a `date_updated` column and leaves it empty.
3. the read state and name of every chat, and its members.

A new row can appear before its body, its chat or its attachment. It is announced when it is
complete, or after 2 s as it is, and announced again as a change when the rest arrives.

### The journal

Every event has a sequence number that only goes up and survives a restart. A client keeps the last
number it handled and reconnects with it: it gets every event after that, then live ones, with
nothing missing in between. The journal keeps 100 000 events. A client that was away for longer, or
that talks to a rebuilt journal (the `epoch` differs), is told to start over with `GET /v1/sync`.

### Sending

A send carries an id the client made up. Petrel writes it to the journal before it does anything
with it, so a repeated request never sends twice: it gets the state of the first one.

| State | Meaning |
| --- | --- |
| `queued` | Written down, nothing done yet |
| `handed` | Given to Messages. From here on it may have been sent |
| `sent` | Its row is in chat.db; the answer has the message |
| `failed` | `reached` says `no` when it certainly was not sent, and `unknown` otherwise |

Petrel never repeats a send by itself. After a crash, a send that was `handed` becomes `failed` with
`reached: unknown`, unless its row is found.

### The driver

Some actions exist only as buttons in Messages. The driver presses them through the
Accessibility API, which macOS offers to assistive programs and which the owner switches on once in
System Settings. Its rules, in order of importance:

1. **Never act on the wrong thing.** A message is opened by its guid
   (`imessage:open?message-guid=`). Before every step that changes something the driver checks that
   Messages has that chat open (it records it in its `CKLastSelectedItemIdentifier` preference) and
   that exactly one bubble matches the message's text, side and time. Otherwise it refuses.
2. **Never disturb a person.** It refuses while Messages is in front, or was used in the last
   15 s, or holds a draft.
3. **Say what happened.** Afterwards the result is read from chat.db. An action is done when the
   database says so.

One action runs at a time.

## Features

How each feature works, and its state in this version. "Database", "script" and "driver" are the
three ways above.

| Feature | How | State |
| --- | --- | --- |
| Chats, messages, members, unread state | database | done |
| Rich text, mentions, text effects | database | done |
| Attachments, stickers, voice messages | database | done |
| Tapbacks and emoji reactions, received | database | done |
| Replies, edits with history, unsent messages | database | done |
| Link previews, polls, Find My and other app cards | database | done |
| Delivery, read and "delivered quietly" receipts | database | done |
| Contacts with photos | database | done |
| Search | database | done |
| Send text and files, to a chat or an address | script | done |
| Send later | journal and script | done |
| Webhooks | journal | done |
| Tapbacks and emoji reactions, sent | driver | planned |
| Replies, sent | driver | planned |
| Edit and unsend | driver | planned |
| Mark read and unread | driver | planned |
| Typing indicator, sent | driver | planned |
| New group, group name and members, leave | driver | planned |
| Notify Anyway, hide alerts, delete | driver | planned |
| Message effects, sent | driver | planned |
| Typing indicator, received | driver, for the open chat only | planned |
| FaceTime calls | needs code inside Apple's apps | not possible with SIP on |

`GET /v1/info` lists what works on this Mac at this moment. A missing permission turns a feature off
there, with a reason a person can act on. Clients show what is listed and nothing else.

## Protocol

HTTP/1.1 and HTTP/2 over TLS, JSON bodies, all times in milliseconds since 1970 (UTC). Everything
is under `/v1`. Unknown fields must be ignored, so fields can be added within a version.

### Trust

At first start Petrel makes a certificate and a token. `petrel pair` prints both as one line:

```
petrel://studio.example.ts.net:7337/#<token>.<sha-256 of the certificate>
```

The client accepts that certificate and no other, and sends `Authorization: Bearer <token>`. A
program that takes the port while Petrel is down does not have the certificate's key, so the client
hangs up before it sends the token. `cert` and `key` in the config use another certificate instead.

Petrel listens on every interface unless `listen` says otherwise. The token is compared in
constant time.

### Reading

| Request | Answer |
| --- | --- |
| `GET /v1/info` | Version, account, link health, features |
| `GET /v1/sync` | Every chat with its last message, and the sequence number this is true for |
| `GET /v1/chats/{chat}` | One chat |
| `GET /v1/chats/{chat}/messages?before=&after=&around=&limit=` | A page, newest first. `before` and `after` are positions, not dates |
| `GET /v1/messages/{message}` | One message |
| `GET /v1/messages?guids=` | Up to 200 messages by guid |
| `GET /v1/search?q=&chat=&from=&has=&since=&until=&limit=` | Newest first |
| `GET /v1/attachments/{attachment}?as=original\|web&size=` | The file, with ranges. `web` turns HEIC into JPEG and CAF into M4A; `size` is the longest side in pixels |
| `GET /v1/contacts` | Names and addresses, with an `ETag` |
| `GET /v1/contacts/{contact}/photo` | |

A position is `<date>.<row>`. Many messages can share a date and a date alone would skip or repeat
them. It is opaque to clients.

### Changing

| Request | Body |
| --- | --- |
| `POST /v1/chats/{chat}/messages` | `{id, text}` or `{id, upload, name}`, with optional `reply_to` |
| `POST /v1/chats` | `{id, addresses, text}` |
| `PUT /v1/uploads/{id}` | A file, to be named in a send |
| `GET /v1/sends/{id}` | The state of a send |
| `POST /v1/messages/{message}/reaction` | `{reaction, part, on}` |
| `POST /v1/messages/{message}/edit` | `{part, text}` |
| `POST /v1/messages/{message}/unsend` | `{part}` |
| `POST /v1/messages/{message}/notify` | |
| `POST /v1/chats/{chat}/read` | `{read}` |
| `POST /v1/chats/{chat}/typing` | `{typing}` |
| `GET`, `POST /v1/scheduled`, `DELETE /v1/scheduled/{id}` | `{id, chat, text, at}` |
| `GET`, `POST /v1/webhooks`, `DELETE /v1/webhooks/{id}` | `{url, events}` |

A send waits up to 30 s for its row and answers `200` with the message. When that takes longer the
answer is `202` with the state so far, and the rest comes over the stream.

Errors are `{error: {code, message}}`. `message` is written for a person. The codes are listed in
`proto::ErrorCode`; `unavailable` means the feature is off on this Mac, `busy` that a person is
using Messages there, and `ambiguous` that the target could not be told apart with certainty.

### The stream

`GET /v1/stream?epoch=<epoch>&after=<seq>` opens a WebSocket. The first frame is `hello`:

```json
{"type": "hello", "epoch": "4f0c…", "seq": 48211, "resumed": true}
```

`resumed: false` means events were missed that the journal no longer has: call `/v1/sync`. Then come
events, each `{"seq", "type", …}`:

| Type | When |
| --- | --- |
| `message` | A new message. `late_ms` is how long after its own date it reached the Mac, when over 30 s |
| `message_changed` | Delivered, read, edited, unsent, reacted to, or its attachment arrived |
| `message_removed` | Deleted on the Mac |
| `chat` | A chat is new or changed, read state included |
| `chat_removed` | |
| `contacts` | The address book changed |
| `send` | A send changed state |
| `link` | The connection to Apple went down or came back. Not numbered |
| `typing` | Not numbered: it means nothing later |

A reaction is no message of its own. It arrives as `message_changed` on the message it is on, with
`reaction` saying what was added or taken away and by whom, so a client can notify about it.

The server pings every 20 s. A client that reads too slowly is disconnected and resumes from
its last number.

### Webhooks

A `POST` of the event as JSON for each numbered event of the types asked for, signed with
`Petrel-Signature: sha256=<HMAC of the body>`. Repeated with growing pauses for a day, in order per hook.

## Storage and permissions

Everything of Petrel's is in `~/Library/Application Support/Petrel`: `config.toml`, `token`,
`cert.pem`, `key.pem` (mode 0600) and `petrel.db`. Uploads are deleted a day after their send.

| Permission | For | Without it |
| --- | --- | --- |
| Full Disk Access | chat.db, attachments, contacts | Petrel does not start, and says why |
| Automation of Messages | sending | Read-only |
| Accessibility | the driver | Everything marked "driver" is off |
| root, once, for `petrel link setup` | the ping | Messages can be late behind a router like the one above |

macOS ties a permission to the program's signature, so releases are signed with one certificate.

Messages' text, names and addresses are never logged.

## Performance budget

Measured on an M-series Mac with a real database (30 000 messages), checked by `petrel bench`.

| What | Budget |
| --- | --- |
| Row committed to frame sent, median | 50 ms |
| `GET /v1/sync` | 50 ms |
| A page of 50 messages | 10 ms |
| Memory, idle | 40 MB |
| CPU, idle | 0.2 % |
