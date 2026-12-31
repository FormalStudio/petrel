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

`apsd` looks for the longest ping interval the network allows: it starts short and grows it for as long as
nothing breaks. Behind these routers that ends in dead connections. One preference caps it. The sandbox of
`apsd` lets it read only its own domain and the global one, so the cap goes in the global one of the system:

```sh
sudo defaults write /Library/Preferences/.GlobalPreferences PCForceDemoMaxHBI -int 240
```

`apsd` reads it when it starts, so it has to restart once (`petrel link setup` does all of this, and
`petrel link undo` takes it back). A ping every four minutes stays under the idle limit of the routers
we know of, and costs a few bytes. The limits that look more fitting, `PCDefaultMaximumKeepAliveInterval`
and its siblings, do not work: `apsd` replaces them, and was at 378 s after a quarter of an hour. Apple
documents none of this and may change it: `petrel link status` reads the interval `apsd` really uses from
its log. The server never needs root. It runs without the setting, and `GET /v1/info` then says that the
link is unprotected.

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

 Find My.app ── Accessibility ──► findmy ──► clients
 Apple Maps ◄───────────────────► maps ◄───── findmy, HTTP API

 apsd ──► link health ──► clients
```

| Part | Job |
| --- | --- |
| `chatdb` | Reads `~/Library/Messages/chat.db`, read-only. Decodes rich text, edits, link previews |
| `watch` | Notices writes to the database and works out which rows are new or changed |
| `journal` | Petrel's own SQLite file: every event with a sequence number, sends, scheduled messages |
| `send` | Sends text and files through Apple events, the interface Messages publishes for scripts |
| `driver` | Works the Messages window through the Accessibility API, for what scripts cannot do |
| `findmy` | Reads the people in the window of Find My, for as long as a client asks |
| `maps` | Asks Apple Maps where an address is, and for pictures of maps, in a process of its own |
| `api` | HTTP and WebSocket over TLS |
| `link` | Sets up the ping, and watches the connection to Apple |

### Watching the database

The watcher sleeps on a kernel event for `chat.db-wal` and wakes on each write, with a poll of
`PRAGMA data_version` every second in case an event is missed. On a wake it reads:

1. rows with a `ROWID` above the last one seen: new messages, whatever their date;
2. the columns that can change (delivered, read, edited, unsent, error, body length, attachment
   state) of the newest 2000 rows, and once at every start of all of them. A digest per row says which
   changed. macOS has a `date_updated` column and leaves it empty;
3. whether a message left its chat, which is how macOS deletes one;
4. the read state and name of every chat, and its members.

A new row can appear before its body, its chat or its attachment. It is announced when it is
complete, or after 2 s as it is, and announced again as a change when the rest arrives.

### The journal

Every event has a sequence number that only goes up and survives a restart. A client keeps the last
number it handled and reconnects with it: it gets every event after that, then live ones, with
nothing missing in between. The journal keeps 20 000 events. A client that was away for longer, or
that talks to a rebuilt journal (the `epoch` differs), is told to start over with `GET /v1/sync`.

An event is on the disk, past its cache, before a client hears of it, so a power failure does not take back
what a client already has. When chat.db is replaced by another one, the journal is rebuilt.

### Sending

A send carries an id the client made up. Petrel writes it to the journal before it does anything
with it, so a repeated request never sends twice: it gets the state of the first one.

| State | Meaning |
| --- | --- |
| `queued` | Written down, nothing done yet |
| `handed` | Given to Messages. From here on it may have been sent |
| `sent` | Its row is in chat.db; the answer has the message |
| `failed` | `reached` says `no` when it certainly was not sent, and `unknown` otherwise |

Messages can have a conversation down as RCS or SMS although the other person writes over iMessage. A
script that sends to that conversation sends over RCS or SMS too, so Petrel then sends to the address over
iMessage. It goes by the newest message of the other person. After an iMessage that failed it sends to the
conversation again, until one gets through or the other person writes over iMessage. A reply is written in
Messages itself, which picks the service.

Petrel never repeats a send by itself. A send whose row does not show up within a minute after
Messages was asked, a crash in between included, becomes `failed` with `reached: unknown`. A client whose
request got no answer asks with `GET /v1/sends/{id}`, or ends it with `DELETE /v1/sends/{id}`: what is still
`queued` is then not sent, and an id the server has not seen is closed, so a request that is still on its
way is not sent either.

### The driver

Some actions exist only as buttons in Messages. The driver presses them through the
Accessibility API, which macOS offers to assistive programs and which the owner switches on once in
System Settings. Its rules, in order of importance:

1. **Never act on the wrong thing.** A message is opened by its guid
   (`imessage:open?message-guid=`). Before every step that changes something the driver checks that
   Messages has that chat open (it records it in its `CKLastSelectedItemIdentifier` preference) and
   that exactly one bubble matches the message's text, side and time. Otherwise it refuses.
2. **Never disturb a person.** It refuses while Messages is in front, or was used in the last
   15 s, or holds a draft. Keys only reach Messages in front, so for what needs them Petrel brings it there
   and puts back what was in front before. It refuses that while somebody uses the Mac at all, and steps
   back at once when somebody starts to. Messages opens every window again that it had when it was quit, and
   the driver works with one. While nobody is there it reopens Messages in the background if the last
   window was closed. It checks every minute and before acting. If Accessibility returns the application
   itself in place of its window, an idle session off the display can still open the conversation
   through its link. This path cannot inspect drafts, so it never writes to the composer or presses keys.
   When selection leaves the chat unread, Petrel checks the selection again and presses the
   Conversation menu's single-chat Mark as Read command. It checks chat.db and queues unconfirmed reads. It only returns to the
   previous chat if that chat is still read. It closes spare windows that hold no draft.
3. **Say what happened.** Afterwards the result is read from chat.db. An action is done when the
   database says so.

One action runs at a time. The Mac's session need not be the one on the display: somebody else can be
using the Mac under their own account.

When Accessibility returns the application instead of a window, Notify Anyway has no menu
command. In an idle session off the display, Petrel can use Screen Recording to locate the
button in the Messages window. The signed helper checks two frames with Vision on the Mac.
It requires the outgoing text above Delivered Quietly and a single Notify Anyway link below.
It saves no images. Petrel rechecks the selected chat and its latest message before sending
the click to Messages. It never queues the click for later.

### Find My

Petrel serves the people whose location the owner sees in Find My. With SIP on Apple closes every direct
way to them: the caches of Find My are encrypted with keys only Apple's programs get, its framework and its
shortcuts refuse a program without Apple's entitlements, and nothing else on the disk has the locations.
What is left is the window of Find My, which has every person's address as text.

1. Petrel starts Find My in the background when a client asks, and moves its window to the edge of the
   displays, where a strip of eight points of it stays in view. A hidden window has nothing in it.
2. It reads the list of people every 5 s. That gives a name, a town and an age.
3. When somebody's location is a new one, it opens that person's page for the whole address, checks that the
   page has the right name, and goes back. It presses nothing else there: the buttons beside it stop sharing.
4. Apple Maps finds the coordinates of the address, once per address. Petrel only takes them when the
   postcode of the answer is in the address, or its street and town are, or its town when it has no postcode.
   Otherwise there is a place without a point.
5. After some minutes in the background Find My stops following people and says "Paused". Petrel then ends it
   and starts it again, in the background too.
6. 150 s after the last request Petrel ends the Find My it started.

Petrel presses nothing while Find My is in front or was in the last 15 s. Somebody who turns to the window
gets it back at its place, and a Find My that was open already stays open.

A location is as exact as its address: about 100 m with a house number and 500 m without. `accuracy` says
which. Find My rounds times down to the minute, and later to the hour and the day.

Find My shows names. A person gets the addresses of the contact with exactly that name. Two contacts with one
name count as one when they share an address, and otherwise neither is taken.

Devices and items are not served: their addresses are on other pages, and no client shows them.

## Features

How each feature works, and its state in this version. "Database", "script" and "driver" are the
three ways above. "With keys" is what refuses while somebody uses the Mac.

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
| Tapbacks and emoji reactions, sent | driver, a new emoji with keys | done |
| Replies, sent | driver, with keys | done |
| Edit and unsend | driver | done |
| Mark read | driver | done |
| Mark unread | driver | done |
| Typing indicator, sent | driver | done |
| New group, group name | driver, with keys | done |
| New members | driver, with keys | done |
| Remove a member, leave a group | driver | built, not tried live |
| Delete a chat | driver | done |
| Notify Anyway | driver | verified off the display on macOS 27.3 |
| Find My locations of people, live | the window of Find My | done |
| Maps | Apple Maps | done |
| Hide alerts | driver | planned |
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
| `GET /v1/chats/{chat}/messages?before=&after=&around=&limit=` | A page, newest first. `before` and `after` are positions, `around` is the guid of a message |
| `GET /v1/messages/{message}` | One message |
| `GET /v1/messages?guids=` | Up to 200 messages by guid |
| `GET /v1/messages?after_row=&limit=` | A page of every chat in the order messages reached the Mac, oldest first. It ends before a message that has no chat yet, for two seconds at most |
| `GET /v1/search?q=&chat=&from=&has=&since=&until=&before=&limit=` | A page, newest first. `chat` and `from` take several values with commas between them, and `from=me` is the owner. `has` is `image`, `video`, `audio`, `file` or `link` |
| `GET /v1/attachments/{attachment}?as=original\|web&size=` | The file, with ranges. `web` turns HEIC into JPEG and CAF into M4A; `size` is the longest side in pixels |
| `GET /v1/contacts` | Names and addresses, with an `ETag` |
| `GET /v1/contacts/{contact}/photo` | |
| `GET /v1/locations` | `{people, read_at}`: what is known at this moment. `read_at` is absent before Find My was read. Petrel follows Find My for 150 s after each request, so a client that shows locations asks every minute |
| `GET /v1/map?latitude=&longitude=&width=&height=&scale=&dark=&span=` | A PNG of Apple Maps with that place in the middle. `width` and `height` are in points, `scale` is 1 to 3 pixels for each, and `span` the metres along the longest side |

A person in `people`:

```json
{"id": "5f0c…", "name": "Ana Díaz", "addresses": ["+34612345678"], "at": 1800000000000,
 "place": "Calle Inventada, 12, 35001 Las Palmas, Canary Islands",
 "point": {"latitude": 28.1, "longitude": -15.4, "accuracy": 100}}
```

`place` and `at` are absent for who has no location, and `point` when Apple Maps does not know the place for
certain.

A position is `<date>.<row>`. Many messages can share a date and a date alone would skip or repeat
them. It is opaque to clients.

### Changing

| Request | Body |
| --- | --- |
| `POST /v1/chats/{chat}/messages` | `{id, text}` or `{id, upload, name}`, with optional `reply_to` |
| `POST /v1/chats` | `{id, addresses, text}` |
| `PUT /v1/uploads/{id}` | A file, to be named in a send |
| `GET /v1/sends/{id}` | The state of a send |
| `DELETE /v1/sends/{id}` | Closes the id, unless Messages was already asked to send it |
| `POST /v1/messages/{message}/reaction` | `{kind, emoji, part, on}` |
| `POST /v1/messages/{message}/edit` | `{part, text}` |
| `POST /v1/messages/{message}/unsend` | `{part}` |
| `POST /v1/messages/{message}/notify` | |
| `POST /v1/chats/{chat}/read` | `{read}`. 202 and the chat as it is when the Mac is too busy to mark it read now: Petrel keeps trying, until it is done or a newer message arrives in the chat, and the `chat` event tells when |
| `POST /v1/chats/{chat}/typing` | `{typing}` |
| `PUT /v1/chats/{chat}/name` | `{name}` |
| `POST /v1/chats/{chat}/members`, `DELETE /v1/chats/{chat}/members/{address}` | `{address}` |
| `POST /v1/chats/{chat}/leave`, `DELETE /v1/chats/{chat}` | |
| `GET`, `POST /v1/scheduled`, `DELETE /v1/scheduled/{id}` | `{id, chat, text, at}` |
| `GET`, `POST /v1/webhooks`, `DELETE /v1/webhooks/{id}` | `{url, events}` |

A send waits up to 30 s for its row and answers `200` with the message. When that takes longer the
answer is `202` with the state so far, and the rest comes over the stream. A send that failed is an answer
like any other. An error means that nothing was written down.

Reactions, edits and the like answer with the message or chat as it is afterwards, once chat.db shows the
result.

Errors are `{error: {code, message}}`. `message` is written for a person. The codes are listed in
`proto::ErrorCode`; `unavailable` means the feature is off on this Mac, `busy` that a person is
using Messages there, and `ambiguous` that the target could not be told apart with certainty.

### The stream

`GET /v1/stream?epoch=<epoch>&after=<seq>` opens a WebSocket. The first frame is `hello`:

```json
{"type": "hello", "epoch": "4f0c…", "seq": 48211, "resumed": true}
```

The stream ends when the Messages database was replaced. The next one has another `epoch`.

Events without a number are not repeated: read `/v1/info` after every connect.

`resumed: false` means events were missed that the journal no longer has: call `/v1/sync`. Then come
events, each `{"seq", "type", …}`:

| Type | When |
| --- | --- |
| `message` | A new message. `late_ms` is how long after its own date it reached the Mac, when over 30 s. `send` is the id of the send it came from |
| `message_changed` | Delivered, read, edited, unsent, reacted to, or its attachment arrived |
| `message_removed` | Deleted on the Mac |
| `chat` | A chat is new or changed, read state included |
| `chat_removed` | |
| `contacts` | The address book changed |
| `scheduled` | The list of scheduled messages changed |
| `send` | A send changed state |
| `link` | The connection to Apple went down or came back. Not numbered |
| `features` | A permission was given or taken away. The whole list, as in `/v1/info`. Not numbered |
| `locations` | Somebody in Find My moved, came or went, while a client asks for them. The whole list, as in `/v1/locations`. Not numbered |
| `typing` | Not numbered: it means nothing later |

A reaction is no message of its own. It arrives as `message_changed` on the message it is on, with
`reaction` saying what was added or taken away and by whom, so a client can notify about it.

The server pings every 20 s. A client that reads too slowly is disconnected and resumes from
its last number.

### Webhooks

A `POST` of the event as JSON for each numbered event of the types asked for, signed with
`Petrel-Signature: sha256=<HMAC-SHA256 of the body>`. The key is the `secret` in the answer that made the
webhook, and is told only there. Repeated with growing pauses for a day, in order per hook.

A webhook goes to the internet. One on this Mac or in its network has to be named by the owner in
`config.toml`, because the token alone must not reach the other services there. The address is checked when
the webhook is made and at every delivery, and redirects are not followed.

```toml
webhook_hosts = ["127.0.0.1:5678", "homeassistant.local:8123"]
```

## Storage and permissions

Everything of Petrel's is in `~/Library/Application Support/Petrel`: `config.toml`, `token`,
`identity.pem`, `petrel.db`, uploads and converted files. Only the owner can read any of it. Uploads are
deleted after a day.

Pictures and sounds from others are converted by Apple's `sips` and `afconvert` in a sandbox: no network, and
nothing of the home directory or of Petrel's folder but a copy of that one file.

A connection on which nobody shows the token ends after 30 seconds. There can be 128 of those, and when
another one comes, one of the address with the most is ended for it.

| Permission | For | Without it |
| --- | --- | --- |
| Full Disk Access | chat.db, attachments, contacts | Petrel does not start, and says why |
| Automation of Messages | sending | Read-only |
| System & App Protection Override for Messages (Accessibility before macOS 27.3) | the driver | Everything marked "driver" is off |
| System & App Protection Override for Find My (Accessibility before macOS 27.3) | locations | `find_my` is off |
| root, once, for `petrel link setup` | the ping | Messages can be late behind a router like the one above |

macOS ties a permission to the program's signature, so releases are signed with one certificate.

Automation is the one that only comes through a question. macOS takes the question back at once when the
desktop of the owner is not on the display, and what it writes down then makes the switch in System
Settings do nothing. So Petrel waits until that desktop is on the display and Messages is open.
`tccutil reset AppleEvents studio.formal.petrel` removes such a leftover.

Messages' text, names, addresses and places are never logged. Apple Maps gets the addresses of people from Find
My and the places of the maps clients ask for, and no names.

## Performance budget

Measured on an M-series Mac with a real database (30 000 messages), checked by `petrel bench`.

| What | Budget |
| --- | --- |
| Row committed to frame sent, median | 50 ms |
| `GET /v1/sync` | 50 ms |
| A page of 50 messages | 10 ms |
| Memory, idle | 40 MB |
| CPU, idle | 0.2 % |
