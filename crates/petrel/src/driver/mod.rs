//! Works the Messages window through the Accessibility API, for what Messages does not let scripts do.
//! `docs/spec.md` has its rules.

use std::path::PathBuf;
use std::time::Duration;

use petrel_proto::{Chat, ErrorCode, Feature, FeatureState, Message, ReactionKind};

#[cfg(test)]
mod fake;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(any(target_os = "macos", test))]
mod messages;
#[cfg(any(target_os = "macos", test))]
mod screen;
#[cfg(any(target_os = "macos", test))]
pub mod system;
#[cfg(test)]
mod tests;

/// Everything a driver does, on whatever Mac it is.
const FEATURES: [Feature; 13] = [
    Feature::React,
    Feature::ReactEmoji,
    Feature::Reply,
    Feature::Edit,
    Feature::Unsend,
    Feature::MarkRead,
    Feature::MarkUnread,
    Feature::Typing,
    Feature::Notify,
    Feature::GroupName,
    Feature::GroupMembers,
    Feature::LeaveGroup,
    Feature::DeleteChat,
];

/// Whether the desktop of this user is the one on the display of the Mac.
pub fn on_console() -> bool {
    #[cfg(target_os = "macos")]
    return mac::on_console();
    #[cfg(not(target_os = "macos"))]
    false
}

/// Reads the conversation around a message as it is now, oldest first.
#[cfg(any(test, target_os = "macos"))]
pub type Near = Box<dyn Fn(&Message) -> Option<Vec<Message>>>;

/// The driver of this Mac. It has to be made on the thread it is used on.
#[cfg(target_os = "macos")]
pub fn open(messages: PathBuf, home: PathBuf) -> impl Driver {
    let near = crate::chatdb::near(messages.clone(), home.clone());
    messages::Messages::new(mac::ThisMac::new(messages, home), Box::new(near))
}

#[cfg(not(target_os = "macos"))]
pub fn open(_: PathBuf, _: PathBuf) -> impl Driver {
    NoMac
}

#[cfg(not(target_os = "macos"))]
struct NoMac;

#[cfg(not(target_os = "macos"))]
impl NoMac {
    const REASON: &str = "this needs Messages on a Mac";
}

#[cfg(not(target_os = "macos"))]
impl Driver for NoMac {
    fn features(&mut self) -> Vec<FeatureState> {
        states(|_| Some(Self::REASON.into()))
    }

    fn perform(&mut self, _: &Action) -> Result<(), Refusal> {
        Err(Refusal::new(ErrorCode::Unavailable, Self::REASON))
    }
}

/// Every feature, with why it does not work now when there is a reason.
fn states(reason: impl Fn(Feature) -> Option<String>) -> Vec<FeatureState> {
    let state = |feature| {
        let reason = reason(feature);
        FeatureState { feature, available: reason.is_none(), reason }
    };
    FEATURES.into_iter().map(state).collect()
}

/// One thing to do in Messages. The messages and chats are as chat.db had them a moment ago.
#[derive(Clone, Debug)]
#[cfg_attr(not(any(target_os = "macos", test)), expect(dead_code, reason = "only a Mac does them"))]
pub enum Action {
    React {
        message: Message,
        part: u32,
        kind: ReactionKind,
        emoji: Option<String>,
        on: bool,
    },
    Reply {
        message: Message,
        part: u32,
        text: String,
    },
    Edit {
        message: Message,
        part: u32,
        text: String,
    },
    Unsend {
        message: Message,
        part: u32,
    },
    Notify {
        message: Message,
    },
    MarkRead {
        chat: Chat,
        read: bool,
    },
    Typing {
        chat: Chat,
        typing: bool,
    },
    /// A new group, or a chat with an address that has none yet.
    Compose {
        addresses: Vec<String>,
        text: String,
    },
    Rename {
        chat: Chat,
        name: String,
    },
    AddMember {
        chat: Chat,
        address: String,
    },
    RemoveMember {
        chat: Chat,
        address: String,
    },
    Leave {
        chat: Chat,
    },
    Delete {
        chat: Chat,
    },
}

/// Nothing was done, unless it says `acted`.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    pub code: ErrorCode,
    /// For a person. It never contains what is in a message.
    pub message: String,
    /// The last button was pressed, so it may have been done all the same.
    pub acted: bool,
}

impl Refusal {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), acted: false }
    }
}

/// Lives on a thread of its own and does one action at a time.
pub trait Driver {
    /// Which features work now, and why the others do not. Called every minute, so it may not touch Messages.
    fn features(&mut self) -> Vec<FeatureState>;

    /// Returns when the last button was pressed. The caller then looks for the result in chat.db.
    fn perform(&mut self, action: &Action) -> Result<(), Refusal>;

    /// Gives it time for what it left to do, between two actions. Says how soon it needs that again.
    fn idle(&mut self) -> Option<Duration> {
        None
    }
}
