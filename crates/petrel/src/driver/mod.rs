//! Works the Messages window through the Accessibility API, for what Messages does not let scripts do.
//! `docs/spec.md` has its rules.

use petrel_proto::{Chat, ErrorCode, Feature, FeatureState, Message, ReactionKind};

/// One thing to do in Messages. The messages and chats are as chat.db had them a moment ago.
#[derive(Clone, Debug)]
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

/// Nothing was done, or it is not known that it was.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    pub code: ErrorCode,
    /// For a person. It never contains what is in a message.
    pub message: String,
}

impl Refusal {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

/// Lives on a thread of its own and does one action at a time.
pub trait Driver {
    /// Which features work now, and why the others do not. Called every minute, so it may not touch Messages.
    fn features(&mut self) -> Vec<FeatureState>;

    /// Returns when the last button was pressed. The caller then looks for the result in chat.db.
    fn perform(&mut self, action: &Action) -> Result<(), Refusal>;
}

pub fn new() -> Box<dyn Driver> {
    Box::new(Nothing)
}

struct Nothing;

impl Driver for Nothing {
    fn features(&mut self) -> Vec<FeatureState> {
        [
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
        ]
        .map(|feature| FeatureState {
            feature,
            available: false,
            reason: Some("this version cannot do that yet".into()),
        })
        .into()
    }

    fn perform(&mut self, _: &Action) -> Result<(), Refusal> {
        Err(Refusal::new(ErrorCode::Unavailable, "this version cannot do that yet"))
    }
}
