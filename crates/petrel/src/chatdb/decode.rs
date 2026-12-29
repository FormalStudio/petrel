//! Turns the blobs of a row into parts, link previews and app cards.

use std::collections::HashMap;

use petrel_proto::{AppCard, Attachment, LinkPreview, Part, Run};
use plist::stream::{BinaryReader, Event};
use plist::{Dictionary, Value};

use super::typedstream::{self, Attribute};

const PART: &str = "__kIMMessagePartAttributeName";
const FILE: &str = "__kIMFileTransferGUIDAttributeName";
const WIDTH: &str = "__kIMInlineMediaWidthAttributeName";
const HEIGHT: &str = "__kIMInlineMediaHeightAttributeName";
const WEB: &[&str] = &["https", "http"];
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
    let next = parts.iter().map(|part| index(part) + 1).max().unwrap_or(0);
    for (index, attachment) in (next..).zip(left.into_iter().flatten()) {
        parts.push(Part::Attachment { index, attachment });
    }
    // Messages puts a line break of its own before a file that came alone, as a part with no bubble.
    parts.retain(|part| !matches!(part, Part::Text { runs, .. } if runs.iter().all(|run| run.text.trim().is_empty())));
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
            link: text_of("__kIMLinkAttributeName").and_then(|url| safe_link(url, &["https", "http", "mailto", "tel"])),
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

/// Objects of a binary property list can be used any number of times, and are written out each time.
/// Some of these come from other people, so what they may grow to is limited.
fn dictionary(blob: Option<&[u8]>) -> Option<Dictionary> {
    let blob = blob?;
    let mut budget = 64 * blob.len() + 65_536;
    let events = BinaryReader::new(std::io::Cursor::new(blob)).map_while(|event| {
        let size = match &event {
            Ok(Event::String(text)) => text.len(),
            Ok(Event::Data(data)) => data.len(),
            // Room is made for all of it before the first entry is read, and arrays can overlap.
            Ok(Event::StartArray(Some(length))) => usize::try_from(*length).ok()?.checked_mul(32)?,
            Ok(Event::StartDictionary(Some(length))) => usize::try_from(*length).ok()?.checked_mul(64)?,
            _ => 0,
        };
        budget = budget.checked_sub(size.checked_add(8)?)?;
        Some(event)
    });
    // Cut short, it does not end, and is refused.
    Value::from_events(events).ok()?.into_dictionary()
}

/// A link other people chose, if it is of a kind that is safe to open.
fn safe_link(url: String, schemes: &[&str]) -> Option<String> {
    let scheme = url.split_once(':')?.0;
    schemes.iter().any(|safe| safe.eq_ignore_ascii_case(scheme)).then_some(url)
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
        card.url = text("URL").and_then(|url| safe_link(url, WEB));
    }
    (None, Some(card))
}

fn preview(archive: &Archive, root: &Dictionary, files: &[String]) -> Option<LinkPreview> {
    let metadata = archive.get(root, "richLinkMetadata")?.as_dictionary()?;
    let url = archive.text_at(metadata, "originalURL").or_else(|| archive.text_at(metadata, "URL"))?;
    let url = safe_link(url, WEB)?;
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

/// Whether the owner turned off alerts for a chat, and the guid of its picture, from `chat.properties`.
pub fn properties(blob: Option<&[u8]>) -> (bool, Option<String>) {
    let mut properties = dictionary(blob).unwrap_or_default();
    let photo = properties.remove("groupPhotoGuid").and_then(Value::into_string).filter(|guid| !guid.is_empty());
    let muted = properties
        .remove("ignoreAlertsFlag")
        .is_some_and(|flag| flag.as_boolean().unwrap_or_else(|| flag.as_unsigned_integer().is_some_and(|n| n != 0)));
    (muted, photo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_links_that_are_safe_to_open_are_passed_on() {
        let safe = |url: &str| safe_link(url.to_owned(), WEB).is_some();
        assert!(safe("https://example.com") && safe("HTTP://example.com"));
        assert!(
            !safe("file:///etc/passwd") && !safe("javascript:alert(1)") && !safe("example.com") && !safe(" https:x")
        );
    }

    #[test]
    fn a_property_list_that_unfolds_without_end_is_refused() {
        // Each array holds the next one twice, 40 deep.
        let mut data = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for next in 1..=40u8 {
            offsets.push(data.len() as u8);
            data.extend([0xa2, next, next]);
        }
        offsets.push(data.len() as u8);
        data.extend([0x51, b'x']);
        let table = data.len() as u64;
        data.extend(&offsets);
        data.extend([0; 6]);
        data.extend([1, 1]);
        data.extend((offsets.len() as u64).to_be_bytes());
        data.extend(0u64.to_be_bytes());
        data.extend(table.to_be_bytes());
        assert!(dictionary(Some(&data)).is_none());
    }

    #[test]
    fn arrays_that_overlap_are_refused() {
        // Every byte of the body is a header of an array that says it goes on to the end.
        let mut data = b"bplist00".to_vec();
        let count = 200u8;
        for _ in 0..count {
            data.extend([0xaf, 0x11, 0x40, 0x00]);
        }
        data.resize(20_000, 1);
        let table = data.len() as u64;
        data.extend((0..count).map(|n| 8 + 4 * (n % 60)));
        data.extend([0; 6]);
        data.extend([1, 1]);
        data.extend(u64::from(count).to_be_bytes());
        data.extend(0u64.to_be_bytes());
        data.extend(table.to_be_bytes());
        assert!(dictionary(Some(&data)).is_none());
    }
}
