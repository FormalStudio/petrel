//! What Petrel and its clients say to each other. `docs/spec.md` explains it.
//!
//! Every time is in milliseconds since 1970, UTC. A field that does not apply is left out, and a
//! client ignores what it does not know, so fields and event types can be added within `/v1`.

use serde::{Deserialize, Serialize};

pub type Millis = i64;
pub type Seq = i64;

pub const DEFAULT_PORT: u16 = 7337;

mod pairing;
pub use pairing::{Pairing, PairingError};

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Service {
    #[default]
    #[serde(rename = "iMessage")]
    IMessage,
    #[serde(rename = "SMS")]
    Sms,
    #[serde(rename = "RCS")]
    Rcs,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Info {
    pub version: String,
    /// The macOS version, such as `27.3`.
    pub macos: String,
    /// The Apple Account Messages is signed in to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub epoch: String,
    pub seq: Seq,
    /// The newest row of the Mac's message table that has no unfinished one before it, for `after_row`.
    #[serde(default)]
    pub row: i64,
    pub link: Link,
    pub features: Vec<FeatureState>,
}

impl Info {
    pub fn can(&self, feature: Feature) -> bool {
        self.features.iter().any(|state| state.feature == feature && state.available)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    SendText,
    SendFile,
    NewChat,
    Schedule,
    React,
    ReactEmoji,
    Reply,
    Edit,
    Unsend,
    MarkRead,
    MarkUnread,
    Typing,
    Notify,
    GroupName,
    GroupMembers,
    LeaveGroup,
    DeleteChat,
    FindMy,
    /// One this version does not know.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeatureState {
    pub feature: Feature,
    pub available: bool,
    /// Why not, in words the owner of the Mac can act on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The Mac's connection to Apple, over which messages arrive.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    /// Absent while it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Millis>,
    /// The Mac pings Apple often enough for routers that forget idle connections.
    pub protected: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chat {
    pub guid: String,
    /// The address of the other person, or the room of a group.
    pub identifier: String,
    /// What the pin list of Messages calls a group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub service: Service,
    pub is_group: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Phone numbers in E.164 and email addresses, without the owner's.
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub muted: bool,
    /// The guid of the attachment that is the group's picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unread: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<Box<Message>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub guid: String,
    /// Where it is in the Mac's table, which numbers messages in the order they arrived there.
    pub row: i64,
    pub chat: String,
    /// The address of who sent it. Absent when it is the owner's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub from_me: bool,
    pub service: Service,
    pub date: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsent_at: Option<Millis>,
    /// A Focus kept it from notifying the other person.
    #[serde(default, skip_serializing_if = "is_false")]
    pub delivered_quietly: bool,
    /// "Notify Anyway" broke through that Focus.
    #[serde(default, skip_serializing_if = "is_false")]
    pub notified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<Reaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<PartRef>,
    /// The message this sticker was put on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker_on: Option<PartRef>,
    /// The style it was sent with, such as `com.apple.MobileSMS.expressivesend.impact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    /// The error code of Messages, when it could not be sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub audio: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<GroupEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkPreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<AppCard>,
}

impl Message {
    /// Its text without formatting. Parts are separated by a line break.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for part in &self.parts {
            if let Part::Text { runs, .. } = part {
                if !text.is_empty() {
                    text.push('\n');
                }
                runs.iter().for_each(|run| text.push_str(&run.text));
            }
        }
        text
    }

    pub fn attachments(&self) -> impl Iterator<Item = &Attachment> {
        self.parts.iter().filter_map(|part| match part {
            Part::Attachment { attachment, .. } => Some(attachment),
            _ => None,
        })
    }

    pub fn position(&self) -> Position {
        Position { date: self.date, row: self.row }
    }
}

/// A place in a conversation. Many messages can share a date, so a date alone is not one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub date: Millis,
    pub row: i64,
}

impl std::fmt::Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.date, self.row)
    }
}

impl std::str::FromStr for Position {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (date, row) = s.split_once('.').ok_or("a position is <date>.<row>")?;
        match (date.parse(), row.parse()) {
            (Ok(date), Ok(row)) => Ok(Self { date, row }),
            _ => Err("a position is <date>.<row>"),
        }
    }
}

/// `index` is the number Messages gives the part. It stays the same when another part is unsent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text { index: u32, runs: Vec<Run> },
    Attachment { index: u32, attachment: Attachment },
    Unsent { index: u32 },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub text: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub underline: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strike: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// The address of who is mentioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention: Option<String>,
    /// The number Messages gives the animation of the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    pub guid: String,
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sticker: bool,
    /// The file is on the Mac and can be downloaded.
    pub ready: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactionKind {
    Love,
    Like,
    Dislike,
    Laugh,
    Emphasize,
    Question,
    Emoji,
    Sticker,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reaction {
    /// The guid of the message the reaction itself is in the Mac's table.
    pub guid: String,
    pub kind: ReactionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub part: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub from_me: bool,
    pub date: Millis,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartRef {
    pub message: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub part: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GroupEvent {
    Renamed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Added {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        who: Option<String>,
    },
    Removed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        who: Option<String>,
    },
    Left,
    PhotoChanged,
    PhotoRemoved,
    /// Something Messages shows as a line in the conversation and Petrel has no name for.
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkPreview {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// The guid of the attachment that holds the picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// A message of an app inside Messages, such as a poll.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppCard {
    pub bundle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Contact {
    pub id: String,
    pub name: String,
    pub addresses: Vec<String>,
    /// Another text for another picture. Absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<String>,
}

/// The people whose location the owner of the Mac sees in Find My.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Locations {
    pub people: Vec<Located>,
    /// When Find My was last read. Absent before the first time: the people then come as an event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<Millis>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Located {
    /// The same for as long as the name in Find My is.
    pub id: String,
    pub name: String,
    /// From the contact with that name. Empty when there is none, or when it could be one of several.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    /// The address as Find My writes it. Absent when it has no location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// When the person was there. Find My rounds it, to an hour or a day when it is long ago.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Millis>,
    /// Absent when Apple Maps does not know the place for certain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<Point>,
}

/// Where Apple Maps has an address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub latitude: f64,
    pub longitude: f64,
    /// In metres.
    pub accuracy: f64,
}

/// Everything a client needs to start, true as of `seq`: open the stream after it and nothing is missed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sync {
    pub epoch: String,
    pub seq: Seq,
    pub chats: Vec<Chat>,
}

/// Newest first, unless it was asked for with `after_row`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub messages: Vec<Message>,
    /// Older messages exist, or newer ones when the page was asked for with `after` or `after_row`.
    pub more: bool,
}

/// The first frame on a stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "hello")]
pub struct Hello {
    pub epoch: String,
    pub seq: Seq,
    /// False when events were missed that the server no longer has. Read `/v1/sync` again.
    pub resumed: bool,
    pub link: Link,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Absent for what means nothing later: `typing`, `link`, `features` and `locations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<Seq>,
    #[serde(flatten)]
    pub body: EventBody,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventBody {
    Message {
        message: Box<Message>,
        /// How long after its own date it reached the Mac, when that is over 30 seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        late_ms: Option<Millis>,
        /// The id of the send this message came from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        send: Option<String>,
    },
    MessageChanged {
        message: Box<Message>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reaction: Option<ReactionChange>,
    },
    MessageRemoved {
        guid: String,
    },
    Chat {
        chat: Box<Chat>,
    },
    ChatRemoved {
        guid: String,
    },
    Contacts,
    /// The list of scheduled messages is another one.
    Scheduled,
    Send {
        send: Send,
    },
    Link {
        link: Link,
    },
    /// What this Mac can do changed. All of it, as in `Info`.
    Features {
        features: Vec<FeatureState>,
    },
    Typing {
        chat: String,
        typing: bool,
    },
    /// Somebody in Find My moved, came or went. All of them, as in `/v1/locations`.
    Locations {
        locations: Locations,
    },
    /// One this version does not know.
    #[serde(other)]
    Unknown,
}

impl EventBody {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Message { .. } => "message",
            Self::MessageChanged { .. } => "message_changed",
            Self::MessageRemoved { .. } => "message_removed",
            Self::Chat { .. } => "chat",
            Self::ChatRemoved { .. } => "chat_removed",
            Self::Contacts => "contacts",
            Self::Scheduled => "scheduled",
            Self::Send { .. } => "send",
            Self::Link { .. } => "link",
            Self::Features { .. } => "features",
            Self::Typing { .. } => "typing",
            Self::Locations { .. } => "locations",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReactionChange {
    pub reaction: Reaction,
    pub added: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Send {
    /// The id the client made up.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    #[serde(flatten)]
    pub state: SendState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SendState {
    Queued,
    /// Given to Messages: from here on it may have been sent.
    Handed,
    Sent {
        message: Box<Message>,
    },
    Failed {
        reached: Reached,
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reached {
    /// It certainly was not sent.
    No,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NewMessage {
    /// Made up by the client and never used again: a repeated request does not send twice.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The id of a file put in `/v1/uploads` before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<PartRef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewChat {
    pub id: String,
    pub addresses: Vec<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct React {
    pub kind: ReactionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    #[serde(default)]
    pub part: u32,
    /// Whether it should be on the message afterwards.
    pub on: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Edit {
    #[serde(default)]
    pub part: u32,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Unsend {
    #[serde(default)]
    pub part: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarkRead {
    pub read: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Typing {
    pub typing: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scheduled {
    pub id: String,
    pub chat: String,
    pub text: String,
    pub at: Millis,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewWebhook {
    pub url: String,
    #[serde(default)]
    pub events: Vec<String>,
}

/// The answer to a new webhook, and the only time its secret is told.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebhookCreated {
    #[serde(flatten)]
    pub webhook: Webhook,
    /// The key of the HMAC in `Petrel-Signature`.
    pub secret: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rename {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub address: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Webhook {
    pub id: String,
    pub url: String,
    /// The event types it is for. Empty means all of them.
    #[serde(default)]
    pub events: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub error: ErrorInfo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub code: ErrorCode,
    /// Written for a person.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The token is missing or wrong.
    Unauthorized,
    /// The request makes no sense, and will not later either.
    Invalid,
    NotFound,
    /// This id was used before for something else.
    Conflict,
    /// Off on this Mac. `GET /v1/info` says why.
    Unavailable,
    /// Somebody is using Messages on the Mac.
    Busy,
    /// The target could not be told apart with certainty, so nothing was done.
    Ambiguous,
    /// Messages did not do it.
    Failed,
    Internal,
    #[serde(other)]
    Unknown,
}
