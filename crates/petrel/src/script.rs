//! Sends through Apple events, the interface Messages has for scripts.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum ScriptError {
    /// Messages certainly did not get it.
    #[error("{0}")]
    Refused(String),
    /// It may have been sent all the same.
    #[error("{0}")]
    Unclear(String),
}

pub enum Target<'a> {
    Chat(&'a str),
    Address(&'a str),
}

pub enum Content<'a> {
    Text(&'a str),
    File(&'a Path),
}

#[cfg(target_os = "macos")]
const NOT_ALLOWED: &str = "macOS does not let Petrel control Messages: allow it on the Mac in System Settings, Privacy & Security, Automation";

/// Why sending does not work now, or None when it does. With `ask`, macOS may put up its question,
/// and this returns when somebody has answered it.
pub fn obstacle(ask: bool) -> Option<String> {
    #[cfg(target_os = "macos")]
    match permission(ask) {
        // Not running. The script starts it.
        0 | -600 => None,
        _ => Some(NOT_ALLOWED.to_owned()),
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ask;
        None
    }
}

#[cfg(target_os = "macos")]
fn permission(ask: bool) -> i32 {
    use std::ffi::c_void;

    #[repr(C, packed(2))]
    struct Desc {
        kind: u32,
        data: *mut c_void,
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn AECreateDesc(kind: u32, data: *const c_void, size: isize, result: *mut Desc) -> i16;
        fn AEDisposeDesc(desc: *mut Desc) -> i16;
        fn AEDeterminePermissionToAutomateTarget(target: *const Desc, class: u32, id: u32, ask: u8) -> i32;
    }

    const BUNDLE: u32 = u32::from_be_bytes(*b"bund");
    const ANY: u32 = u32::from_be_bytes(*b"****");
    let messages = b"com.apple.MobileSMS";
    let mut target = Desc { kind: 0, data: std::ptr::null_mut() };
    // SAFETY: the size is the one of the bytes, and the descriptor is disposed of once it was made.
    unsafe {
        let made = AECreateDesc(BUNDLE, messages.as_ptr().cast(), messages.len() as isize, &raw mut target);
        if made != 0 {
            return made.into();
        }
        let answer = AEDeterminePermissionToAutomateTarget(&raw const target, ANY, ANY, ask.into());
        AEDisposeDesc(&raw mut target);
        answer
    }
}

/// Longer than the script gives Messages, so that it is the script that gives up.
const LIMIT: Duration = Duration::from_secs(30);

pub async fn send(target: Target<'_>, content: Content<'_>) -> Result<(), ScriptError> {
    // Tests can run on a Mac where somebody is signed in.
    if cfg!(test) {
        return Err(ScriptError::Refused("a test sends nothing".to_owned()));
    }
    // Without the permission Messages never gets the event, and the script waits for nothing.
    if let Ok(Some(reason)) = tokio::task::spawn_blocking(|| obstacle(false)).await {
        return Err(ScriptError::Refused(reason));
    }
    let source = source(&target, &content);
    let refused = |error: std::io::Error| ScriptError::Refused(format!("the script did not start: {error}"));
    // Other users of the Mac can see the arguments of a program, so the text goes in through a pipe.
    let mut child = Command::new("/usr/bin/osascript")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(refused)?;
    let mut input = child.stdin.take().ok_or_else(|| ScriptError::Refused("the script did not start".to_owned()))?;
    input.write_all(source.as_bytes()).await.map_err(refused)?;
    drop(input);
    match tokio::time::timeout(LIMIT, child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => Err(explain(&String::from_utf8_lossy(&output.stderr))),
        Ok(Err(error)) => Err(ScriptError::Unclear(error.to_string())),
        Err(_) => Err(ScriptError::Unclear("Messages did not answer".to_owned())),
    }
}

fn source(target: &Target, content: &Content) -> String {
    let target = match target {
        Target::Chat(guid) => format!("chat id {}", literal(guid)),
        Target::Address(address) => {
            format!("participant {} of (first account whose service type is iMessage)", literal(address))
        }
    };
    let content = match content {
        Content::Text(text) => literal(text),
        Content::File(path) => format!("(POSIX file {})", literal(&path.to_string_lossy())),
    };
    format!(
        "with timeout of 25 seconds\ntell application \"Messages\"\nset theTarget to {target}\nsend {content} to theTarget\nend tell\nend timeout\n"
    )
}

fn literal(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        if matches!(c, '"' | '\\') {
            quoted.push('\\');
        }
        // A NUL ends the script, and Messages shows nothing for it anyway.
        if c != '\0' {
            quoted.push(c);
        }
    }
    quoted.push('"');
    quoted
}

/// The message of an error can quote the text, so only its number is used.
fn explain(error: &str) -> ScriptError {
    let number = error.trim_end().rsplit_once('(').and_then(|(_, end)| end.trim_end_matches(')').parse::<i32>().ok());
    let refused = |why: &str| ScriptError::Refused(why.to_owned());
    match number {
        Some(-1743) => refused(
            "macOS does not let Petrel control Messages: allow it in System Settings, Privacy & Security, Automation",
        ),
        Some(-1728) => refused("Messages does not have this chat"),
        Some(-600 | -10810) => refused("Messages is not running"),
        Some(-2740 | -2741) => refused("the script is not valid"),
        Some(-1712) => ScriptError::Unclear("Messages did not answer".to_owned()),
        Some(number) => ScriptError::Unclear(format!("Messages answered with error {number}")),
        None => ScriptError::Unclear("Messages answered with an error".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_cannot_leave_its_quotes() {
        let text = "a\" & (do shell script \"id\") & \"\\\nb\0";
        let source = source(&Target::Chat("any;-;x\"y"), &Content::Text(text));
        assert!(source.contains(r#"set theTarget to chat id "any;-;x\"y""#));
        assert!(source.contains("send \"a\\\" & (do shell script \\\"id\\\") & \\\"\\\\\nb\" to theTarget"));
    }

    #[test]
    fn errors_say_whether_it_can_have_been_sent_and_quote_nothing() {
        let error = explain("12:40: execution error: Messages got an error: Can’t get chat id \"secret\". (-1728)\n");
        assert_eq!(error, ScriptError::Refused("Messages does not have this chat".to_owned()));
        // The connection is gone, which happens when Messages quits with the event in its hands.
        for unclear in ["AppleEvent timed out. (-1712)", "Connection is invalid. (-609)"] {
            assert!(matches!(explain(unclear), ScriptError::Unclear(_)));
        }
        assert_eq!(explain("secret").to_string(), "Messages answered with an error");
    }
}
