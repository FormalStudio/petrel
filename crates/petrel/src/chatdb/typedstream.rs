//! Reads the `typedstream` archives Messages keeps rich text in (`message.attributedBody`): the
//! output of `NSArchiver`, which nothing outside Apple's frameworks reads.
//!
//! A stream is a list of values, each after a type in Objective-C's encoding. Strings, and
//! apart from them objects, classes and C strings, are written once and named by number after that.
//! The input comes from other people's messages, so every length is checked and nesting is limited.

use std::rc::Rc;

const NEW: u8 = 0x84;
const NIL: u8 = 0x85;
const END: u8 = 0x86;
const FIRST_REFERENCE: i64 = -110;
const MAX_DEPTH: usize = 64;
/// Real types are a few characters. A long one would be walked again for every value.
const MAX_TYPE: usize = 256;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("not a readable typedstream: {0}")]
pub struct Unreadable(&'static str);

type Result<T> = std::result::Result<T, Unreadable>;

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Nil,
    Int(i64),
    Float(f64),
    Bytes(Rc<[u8]>),
    /// An index into `Reader::objects`.
    Object(usize),
}

#[derive(Debug)]
enum Slot {
    /// An object whose contents are still being read. Something inside can refer to it already.
    Open,
    Class {
        name: Rc<[u8]>,
        parent: Option<usize>,
    },
    CString(Rc<[u8]>),
    Object {
        class: usize,
        values: Vec<Value>,
    },
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
    strings: Vec<Rc<[u8]>>,
    objects: Vec<Slot>,
    /// How many values may still be read. Types can describe any number of them that take no bytes.
    budget: usize,
}

/// What an attribute of the text can hold.
#[derive(Clone, Debug, PartialEq)]
pub enum Attribute {
    Text(String),
    Number(f64),
    Other,
}

impl Attribute {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn number(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub attributes: Rc<Vec<(String, Attribute)>>,
}

impl Run {
    pub fn get(&self, name: &str) -> Option<&Attribute> {
        self.attributes.iter().find(|(key, _)| key == name).map(|(_, value)| value)
    }
}

/// The text of an archived `NSAttributedString`, cut where its attributes change.
pub fn attributed_string(data: &[u8]) -> Result<Vec<Run>> {
    let mut reader = Reader { data, at: 0, strings: Vec::new(), objects: Vec::new(), budget: 4 * data.len() };
    reader.header()?;
    let root = reader.group(0)?;
    let Some(Value::Object(root)) = root.first() else { return Err(Unreadable("no object")) };
    reader.runs(*root)
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8> {
        let byte = *self.data.get(self.at).ok_or(Unreadable("cut off"))?;
        self.at += 1;
        Ok(byte)
    }

    fn take(&mut self, length: usize) -> Result<&[u8]> {
        let end = self.at.checked_add(length).filter(|end| *end <= self.data.len()).ok_or(Unreadable("cut off"))?;
        let bytes = &self.data[self.at..end];
        self.at = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| Unreadable("cut off"))
    }

    fn integer_from(&mut self, head: u8) -> Result<i64> {
        Ok(match head {
            0x81 => i16::from_le_bytes(self.array()?).into(),
            0x82 => i32::from_le_bytes(self.array()?).into(),
            0x83..=0x91 => return Err(Unreadable("a number was expected")),
            _ => (head as i8).into(),
        })
    }

    fn integer(&mut self) -> Result<i64> {
        let head = self.byte()?;
        self.integer_from(head)
    }

    /// A length is unsigned, and written in the same bytes as a signed number.
    fn length(&mut self) -> Result<usize> {
        let head = self.byte()?;
        Ok(match head {
            0x81 => u16::from_le_bytes(self.array()?).into(),
            0x82 => u32::from_le_bytes(self.array()?) as usize,
            0..=0x7f => head.into(),
            _ => return Err(Unreadable("a length was expected")),
        })
    }

    fn reference(&mut self, head: u8) -> Result<usize> {
        usize::try_from(self.integer_from(head)? - FIRST_REFERENCE).map_err(|_| Unreadable("a bad reference"))
    }

    fn header(&mut self) -> Result<()> {
        if self.byte()? != 4 {
            return Err(Unreadable("an unknown version"));
        }
        let length = self.length()?;
        if self.take(length)? != b"streamtyped" {
            return Err(Unreadable("no header"));
        }
        self.integer().map(drop)
    }

    fn string(&mut self) -> Result<Rc<[u8]>> {
        match self.byte()? {
            NEW => {
                let length = self.length()?;
                let string: Rc<[u8]> = self.take(length)?.into();
                self.strings.push(string.clone());
                Ok(string)
            }
            head => {
                let index = self.reference(head)?;
                self.strings.get(index).cloned().ok_or(Unreadable("a bad reference"))
            }
        }
    }

    fn group(&mut self, depth: usize) -> Result<Vec<Value>> {
        let types = self.string()?;
        if types.len() > MAX_TYPE {
            return Err(Unreadable("a bad type"));
        }
        let mut rest = &types[..];
        let mut values = Vec::new();
        while !rest.is_empty() {
            rest = self.value(rest, &mut values, depth)?;
        }
        Ok(values)
    }

    /// Reads one value of the first type in `types`, and gives the types after it.
    fn value<'t>(&mut self, types: &'t [u8], values: &mut Vec<Value>, depth: usize) -> Result<&'t [u8]> {
        if depth > MAX_DEPTH {
            return Err(Unreadable("too deep"));
        }
        self.budget = self.budget.checked_sub(1).ok_or(Unreadable("too much in it"))?;
        let (kind, rest) = types.split_first().ok_or(Unreadable("no type"))?;
        values.push(match kind {
            b'@' => self.object(depth + 1)?,
            b'c' | b'C' | b'B' => Value::Int((self.byte()? as i8).into()),
            b's' | b'S' | b'i' | b'I' | b'l' | b'L' | b'q' | b'Q' => Value::Int(self.integer()?),
            b'f' => match self.byte()? {
                0x83 => Value::Float(f32::from_le_bytes(self.array()?).into()),
                head => Value::Float(self.integer_from(head)? as f64),
            },
            b'd' => match self.byte()? {
                0x83 => Value::Float(f64::from_le_bytes(self.array()?)),
                head => Value::Float(self.integer_from(head)? as f64),
            },
            b'+' => {
                let length = self.length()?;
                Value::Bytes(self.take(length)?.into())
            }
            b'*' => self.c_string()?,
            b'[' => return self.fixed_array(rest, values, depth),
            b'{' => {
                let named = rest.iter().position(|byte| *byte == b'=').ok_or(Unreadable("a bad type"))?;
                let mut rest = &rest[named + 1..];
                while rest.first() != Some(&b'}') {
                    rest = self.value(rest, values, depth + 1)?;
                }
                return Ok(&rest[1..]);
            }
            _ => return Err(Unreadable("an unknown type")),
        });
        Ok(rest)
    }

    fn fixed_array<'t>(&mut self, types: &'t [u8], values: &mut Vec<Value>, depth: usize) -> Result<&'t [u8]> {
        let digits = types.iter().take_while(|byte| byte.is_ascii_digit()).count();
        let count: usize =
            std::str::from_utf8(&types[..digits]).ok().and_then(|s| s.parse().ok()).ok_or(Unreadable("a bad type"))?;
        let element = &types[digits..];
        if let Some(rest) = element.strip_prefix(b"c]").or(element.strip_prefix(b"C]")) {
            values.push(Value::Bytes(self.take(count)?.into()));
            return Ok(rest);
        }
        let mut rest = element;
        if count == 0 {
            return Err(Unreadable("an empty array"));
        }
        for _ in 0..count {
            rest = self.value(element, values, depth + 1)?;
        }
        rest.strip_prefix(b"]").ok_or(Unreadable("a bad type"))
    }

    fn c_string(&mut self) -> Result<Value> {
        match self.byte()? {
            NIL => Ok(Value::Nil),
            NEW => {
                let index = self.objects.len();
                self.objects.push(Slot::Open);
                let string = self.string()?;
                self.objects[index] = Slot::CString(string);
                Ok(Value::Object(index))
            }
            head => Ok(Value::Object(self.reference(head)?)),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value> {
        match self.byte()? {
            NIL => Ok(Value::Nil),
            NEW => {
                let index = self.objects.len();
                self.objects.push(Slot::Open);
                let class = self.class(depth)?.ok_or(Unreadable("an object without a class"))?;
                let mut values = Vec::new();
                while *self.data.get(self.at).ok_or(Unreadable("cut off"))? != END {
                    values.extend(self.group(depth)?);
                }
                self.at += 1;
                self.objects[index] = Slot::Object { class, values };
                Ok(Value::Object(index))
            }
            head => Ok(Value::Object(self.reference(head)?)),
        }
    }

    fn class(&mut self, depth: usize) -> Result<Option<usize>> {
        if depth > MAX_DEPTH {
            return Err(Unreadable("too deep"));
        }
        match self.byte()? {
            NIL => Ok(None),
            NEW => {
                let name = self.string()?;
                self.integer()?;
                let index = self.objects.len();
                self.objects.push(Slot::Open);
                let parent = self.class(depth + 1)?;
                self.objects[index] = Slot::Class { name, parent };
                Ok(Some(index))
            }
            head => Ok(Some(self.reference(head)?)),
        }
    }

    fn is(&self, class: usize, wanted: &[u8]) -> bool {
        let mut next = Some(class);
        // A damaged stream can name a class as its own parent.
        for _ in 0..MAX_DEPTH {
            match next.and_then(|index| self.objects.get(index)) {
                Some(Slot::Class { name, .. }) if **name == *wanted => return true,
                Some(Slot::Class { parent, .. }) => next = *parent,
                _ => return false,
            }
        }
        false
    }

    fn instance(&self, value: &Value, class: &[u8]) -> Option<&[Value]> {
        let Value::Object(index) = value else { return None };
        match self.objects.get(*index)? {
            Slot::Object { class: actual, values } if self.is(*actual, class) => Some(values),
            _ => None,
        }
    }

    fn text(&self, value: &Value) -> Option<String> {
        match self.instance(value, b"NSString")?.first()? {
            Value::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        }
    }

    fn attribute(&self, value: &Value) -> Attribute {
        if let Some(text) = self.text(value) {
            return Attribute::Text(text);
        }
        if let Some(values) = self.instance(value, b"NSNumber") {
            return match values.last() {
                Some(Value::Int(number)) => Attribute::Number(*number as f64),
                Some(Value::Float(number)) => Attribute::Number(*number),
                _ => Attribute::Other,
            };
        }
        let url = self.instance(value, b"NSURL").and_then(|values| values.iter().find_map(|value| self.text(value)));
        url.map_or(Attribute::Other, Attribute::Text)
    }

    fn attributes(&self, value: &Value) -> Result<Vec<(String, Attribute)>> {
        let Some(values) = self.instance(value, b"NSDictionary") else { return Ok(Vec::new()) };
        let mut found = Vec::new();
        let mut size = 0;
        for pair in values.get(1..).unwrap_or_default().chunks_exact(2) {
            let Some(name) = self.text(&pair[0]) else { continue };
            let attribute = self.attribute(&pair[1]);
            size += name.len() + attribute.text().map_or(0, str::len);
            if size > 16 * self.data.len() {
                return Err(Unreadable("too much in it"));
            }
            found.push((name, attribute));
        }
        Ok(found)
    }

    fn runs(&self, root: usize) -> Result<Vec<Run>> {
        let values =
            self.instance(&Value::Object(root), b"NSAttributedString").ok_or(Unreadable("no attributed string"))?;
        let mut values = values.iter();
        let text = values.next().and_then(|value| self.text(value)).ok_or(Unreadable("no text"))?;
        let mut rest = &text[..];
        let mut known: Vec<Rc<Vec<(String, Attribute)>>> = Vec::new();
        let mut runs = Vec::new();
        // Runs share their attributes, and attributes share their strings. Written out, a few bytes
        // could stand for gigabytes.
        let mut budget = 16 * self.data.len() + 65_536;
        while let (Some(Value::Int(number)), Some(Value::Int(length))) = (values.next(), values.next()) {
            // The first run with new attributes brings them, and later ones name them by number.
            let index = usize::try_from(*number - 1).map_err(|_| Unreadable("a bad run"))?;
            if index == known.len() {
                known.push(Rc::new(self.attributes(values.next().ok_or(Unreadable("a bad run"))?)?));
            }
            let attributes = known.get(index).ok_or(Unreadable("a bad run"))?.clone();
            let size: usize = attributes.iter().map(|(_, value)| 8 + value.text().map_or(0, str::len)).sum();
            budget = budget.checked_sub(size).ok_or(Unreadable("too much in it"))?;
            let (run, after) = split_utf16(rest, usize::try_from(*length).map_err(|_| Unreadable("a bad run"))?);
            runs.push(Run { text: run.to_owned(), attributes });
            rest = after;
        }
        if !rest.is_empty() {
            runs.push(Run { text: rest.to_owned(), attributes: Rc::default() });
        }
        Ok(runs)
    }
}

/// Cuts after `length` UTF-16 units, the way `NSString` counts.
fn split_utf16(text: &str, length: usize) -> (&str, &str) {
    let mut units = 0;
    let end = text.char_indices().find(|(_, c)| {
        let here = units >= length;
        units += c.len_utf16();
        here
    });
    text.split_at(end.map_or(text.len(), |(at, _)| at))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/fixtures/{name}.typedstream", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn plain_text() {
        let runs = attributed_string(&fixture("plain")).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "Hello there");
        assert_eq!(runs[0].get("__kIMMessagePartAttributeName"), Some(&Attribute::Number(0.0)));
        assert_eq!(runs[0].get("__kIMBaseWritingDirectionAttributeName"), Some(&Attribute::Number(-1.0)));
    }

    #[test]
    fn a_length_over_32767_bytes() {
        let runs = attributed_string(&fixture("long")).unwrap();
        assert_eq!(runs.iter().map(|run| run.text.chars().count()).sum::<usize>(), 40_000);
        assert_eq!(runs.len(), 1);
    }

    #[test]
    fn formatting_is_cut_in_utf16_units() {
        let runs = attributed_string(&fixture("rich")).unwrap();
        let texts: Vec<_> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, ["Hi ", "@Ana", " 👩‍🚀 bold", " see example.com", " big"]);
        assert_eq!(runs[1].get("__kIMMentionConfirmedMention").unwrap().text(), Some("+15555550100"));
        assert_eq!(runs[2].get("__kIMTextBoldAttributeName").unwrap().number(), Some(1.0));
        assert_eq!(runs[3].get("__kIMLinkAttributeName").unwrap().text(), Some("https://example.com/a?b=c"));
        assert_eq!(runs[4].get("__kIMTextEffectAttributeName").unwrap().number(), Some(5.0));
    }

    #[test]
    fn attachments_between_text() {
        let runs = attributed_string(&fixture("mixed")).unwrap();
        let guid = |run: &Run| run.get("__kIMFileTransferGUIDAttributeName").and_then(|v| v.text().map(str::to_owned));
        assert_eq!(runs.iter().map(guid).collect::<Vec<_>>(), [Some("at_0_A".into()), None, Some("at_2_A".into())]);
        assert_eq!(runs[0].get("__kIMInlineMediaWidthAttributeName").unwrap().number(), Some(640.5));
        assert_eq!(runs[0].get("__kIMInlineMediaHeightAttributeName").unwrap().number(), Some(480.0));
    }

    #[test]
    fn data_that_looks_like_markers() {
        let runs = attributed_string(&fixture("data")).unwrap();
        assert_eq!(runs[0].text, "at 5pm");
        assert_eq!(runs[0].get("__kIMDataDetectedAttributeName"), Some(&Attribute::Other));
    }

    #[test]
    fn a_damaged_stream_is_an_error_and_never_a_panic() {
        for name in ["plain", "rich", "mixed", "data"] {
            let good = fixture(name);
            for end in 0..good.len() {
                assert!(attributed_string(&good[..end]).is_err(), "{name} cut at {end}");
            }
            for at in 0..good.len() {
                for byte in [0, 0x7f, 0x81, 0x82, NEW, NIL, END, 0x92, 0xff] {
                    let mut bad = good.clone();
                    bad[at] = byte;
                    let _ = attributed_string(&bad);
                }
            }
        }
    }

    /// `body` is what follows the class of the string in a stream with one group of `types`.
    fn stream(types: &[u8], body: &[u8]) -> Vec<u8> {
        let mut data = b"\x04\x0bstreamtyped\x81\xe8\x03\x84".to_vec();
        data.push(types.len() as u8);
        data.extend(types);
        data.extend(body);
        data
    }

    #[test]
    fn types_that_take_no_bytes_run_out() {
        for types in [&b"[99999999{=}]"[..], b"[9999[9999[9999{=}]]]", b"[0i]"] {
            assert!(attributed_string(&stream(types, &[1; 64])).is_err());
        }
    }
}
