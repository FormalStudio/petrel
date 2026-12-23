//! Turns the blobs of a row into parts, link previews and app cards.

use std::collections::HashMap;

use petrel_proto::{AppCard, Attachment, LinkPreview, Part, Run};
use plist::{Dictionary, Value};

use super::typedstream::{self, Attribute};

const PART: &str = "__kIMMessagePartAttributeName";
const FILE: &str = "__kIMFileTransferGUIDAttributeName";
const WIDTH: &str = "__kIMInlineMediaWidthAttributeName";
const HEIGHT: &str = "__kIMInlineMediaHeightAttributeName";
/// What stands in the text where an attachment is.
const OBJECT: char = '\u{FFFC}';
const LINK_BALLOON: &str = "com.apple.messages.URLBalloonProvider";

pub struct Body<'a> {
    pub text: Option<&'a str>,
    pub attributed: Option<&'a [u8]>,
    pub summary: Option<&'a [u8]>,
    pub attachments: Vec<Attachment>,
}

pub fn parts(body: Body) -> Vec<Part> {
    let mut left: Vec<Option<Attachment>> = body.attachments.into_iter().map(Some).collect();
    let mut parts = Vec::new();
    match body.attributed.map(typedstream::attributed_string) {
        Some(Ok(runs)) => from_runs(&runs, &mut left, &mut parts),
        // The plain copy of the text is what is left when the rich one cannot be read.
        _ => {
            let text: String = body.text.unwrap_or_default().chars().filter(|c| *c != OBJECT).collect();
            if !text.is_empty() {
                parts.push(Part::Text { index: 0, runs: vec![Run { text, ..Run::default() }] });
            }
        }
    }
    // A file the text does not place still belongs to the message.
    let mut next = parts.iter().map(|part| index(part) + 1).max().unwrap_or(0);
    for attachment in left.into_iter().flatten() {
        parts.push(Part::Attachment { index: next, attachment });
        next += 1;
    }
    for gone in unsent_parts(body.summary) {
        if !parts.iter().any(|part| index(part) == gone) {
            parts.push(Part::Unsent { index: gone });
        }
    }
    parts.sort_by_key(index);
    parts
}

fn index(part: &Part) -> u32 {
    match part {
        Part::Text { index, .. } | Part::Attachment { index, .. } | Part::Unsent { index } => *index,
    }
}

fn from_runs(source: &[typedstream::Run], left: &mut [Option<Attachment>], parts: &mut Vec<Part>) {
    for run in source {
        let number = |name| run.get(name).and_then(Attribute::number);
        let on = |name| number(name).is_some_and(|value| value != 0.0);
        let at = number(PART).filter(|part| (0.0..10_000.0).contains(part)).unwrap_or(0.0) as u32;
        if let Some(guid) = run.get(FILE).and_then(Attribute::text) {
            let Some(mut attachment) =
                left.iter_mut().find(|a| a.as_ref().is_some_and(|a| a.guid == guid)).and_then(Option::take)
            else {
                continue;
            };
            let size =
                |name| number(name).filter(|side| (1.0..100_000.0).contains(side)).map(|side| side.round() as u32);
            attachment.width = attachment.width.or(size(WIDTH));
            attachment.height = attachment.height.or(size(HEIGHT));
            parts.push(Part::Attachment { index: at, attachment });
            continue;
        }
        let text: String = run.text.chars().filter(|c| *c != OBJECT).collect();
        if text.is_empty() {
            continue;
        }
        let text_of = |name| run.get(name).and_then(Attribute::text).map(str::to_owned);
        let run = Run {
            text,
            bold: on("__kIMTextBoldAttributeName"),
            italic: on("__kIMTextItalicAttributeName"),
            underline: on("__kIMTextUnderlineAttributeName"),
            strike: on("__kIMTextStrikethroughAttributeName"),
            link: text_of("__kIMLinkAttributeName"),
            mention: text_of("__kIMMentionConfirmedMention"),
            effect: number("__kIMTextEffectAttributeName").map(|effect| effect as i64),
        };
        match parts.last_mut() {
            Some(Part::Text { index, runs }) if *index == at => match runs.last_mut() {
                Some(last) if same_style(last, &run) => last.text.push_str(&run.text),
                _ => runs.push(run),
            },
            _ => parts.push(Part::Text { index: at, runs: vec![run] }),
        }
    }
}

fn same_style(a: &Run, b: &Run) -> bool {
    let bare = |run: &Run| Run { text: String::new(), ..run.clone() };
    bare(a) == bare(b)
}

fn dictionary(blob: Option<&[u8]>) -> Option<Dictionary> {
    Value::from_reader(std::io::Cursor::new(blob?)).ok()?.into_dictionary()
}

fn unsent_parts(summary: Option<&[u8]>) -> Vec<u32> {
    let Some(summary) = dictionary(summary) else { return Vec::new() };
    let gone = summary.get("rp").and_then(Value::as_array).into_iter().flatten();
    gone.filter_map(|part| part.as_unsigned_integer()?.try_into().ok()).collect()
}

/// An `NSKeyedArchiver` archive, whose objects refer to each other by number.
struct Archive {
    objects: Vec<Value>,
    root: Value,
}

impl Archive {
    fn read(blob: &[u8]) -> Option<Self> {
        let mut archive = dictionary(Some(blob))?;
        let root = archive.get("$top")?.as_dictionary()?.get("root")?.clone();
        Some(Self { objects: archive.remove("$objects")?.into_array()?, root })
    }

    fn follow<'a>(&'a self, value: &'a Value) -> Option<&'a Value> {
        match value {
            // Number 0 is always the archive's nil.
            Value::Uid(uid) if uid.get() == 0 => None,
            Value::Uid(uid) => self.objects.get(usize::try_from(uid.get()).ok()?),
            other => Some(other),
        }
    }

    fn get<'a>(&'a self, object: &'a Dictionary, key: &str) -> Option<&'a Value> {
        self.follow(object.get(key)?)
    }

    fn text(&self, value: &Value) -> Option<String> {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Dictionary(object) => {
                let inner = self.get(object, "NS.relative").or_else(|| self.get(object, "NS.string"))?;
                inner.as_string()?.to_owned()
            }
            _ => return None,
        };
        Some(text).filter(|text| !text.is_empty())
    }

    fn text_at(&self, object: &Dictionary, key: &str) -> Option<String> {
        self.text(self.get(object, key)?)
    }

    /// The entries of an archived `NSDictionary`.
    fn entries<'a>(&'a self, object: &'a Dictionary) -> HashMap<&'a str, &'a Value> {
        let list = |key| object.get(key).and_then(Value::as_array).into_iter().flatten();
        list("NS.keys")
            .zip(list("NS.objects"))
            .filter_map(|(key, value)| Some((self.follow(key)?.as_string()?, self.follow(value)?)))
            .collect()
    }
}

/// `files` are the guids of the message's attachments, in order: a preview names its picture by number.
pub fn balloon(bundle: &str, payload: Option<&[u8]>, files: &[String]) -> (Option<LinkPreview>, Option<AppCard>) {
    let archive = payload.and_then(Archive::read);
    let root = archive.as_ref().and_then(|archive| archive.follow(&archive.root)?.as_dictionary());
    // An app from the store is `<provider>:<team>:<bundle>`.
    let name = bundle.rsplit(':').next().unwrap_or(bundle);
    if name == LINK_BALLOON {
        return (archive.as_ref().zip(root).and_then(|(archive, root)| preview(archive, root, files)), None);
    }
    let mut card = AppCard { bundle: name.to_owned(), ..AppCard::default() };
    if let Some((archive, root)) = archive.as_ref().zip(root) {
        let entries = archive.entries(root);
        let text = |key: &str| entries.get(key).and_then(|value| archive.text(value));
        card.name = text("an");
        card.text = text("ldtext").or_else(|| text("caption"));
        // A data URL holds the app's whole state, and is of no use to anybody else.
        card.url = text("URL").filter(|url| url.starts_with("https://") || url.starts_with("http://"));
    }
    (None, Some(card))
}

fn preview(archive: &Archive, root: &Dictionary, files: &[String]) -> Option<LinkPreview> {
    let metadata = archive.get(root, "richLinkMetadata")?.as_dictionary()?;
    let url = archive.text_at(metadata, "originalURL").or_else(|| archive.text_at(metadata, "URL"))?;
    let picture = |key| {
        let image = archive.get(metadata, key)?.as_dictionary()?;
        let index = archive.get(image, "richLinkImageAttachmentSubstituteIndex")?.as_unsigned_integer()?;
        files.get(usize::try_from(index).ok()?).cloned()
    };
    Some(LinkPreview {
        url,
        title: archive.text_at(metadata, "title"),
        summary: archive.text_at(metadata, "summary"),
        site: archive.text_at(metadata, "siteName"),
        image: picture("image").or_else(|| picture("icon")),
    })
}

/// Whether the owner turned off alerts for a chat, from `chat.properties`.
pub fn muted(properties: Option<&[u8]>) -> bool {
    let flag = dictionary(properties).and_then(|mut properties| properties.remove("ignoreAlertsFlag"));
    flag.is_some_and(|flag| flag.as_boolean().unwrap_or_else(|| flag.as_unsigned_integer().is_some_and(|n| n != 0)))
}
