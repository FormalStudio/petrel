//! Files of messages, as they are or in a form every client shows.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use petrel_proto::ErrorCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::app::{App, Result};
use crate::chatdb::AttachmentFile;
use crate::config::private_folder;
use crate::driver::Refusal;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Form {
    #[default]
    Original,
    Web,
}

/// Converting takes a core each.
static CONVERTING: Semaphore = Semaphore::const_new(3);

pub struct Served {
    pub path: PathBuf,
    pub mime: String,
    /// It will not change any more.
    pub whole: bool,
}

pub async fn file(app: &Arc<App>, guid: String, form: Form, size: Option<u32>) -> Result<Served> {
    let gone = || Refusal::new(ErrorCode::NotFound, "the file is not on the Mac");
    let found = app.read(move |db| db.attachment_file(&guid)).await?;
    let AttachmentFile { path, mime, whole } =
        found.ok_or_else(|| Refusal::new(ErrorCode::NotFound, "there is no such attachment"))?;
    let data = tokio::fs::metadata(&path).await.map_err(|_| gone())?;
    if !data.is_file() {
        return Err(gone());
    }
    let mime = mime.unwrap_or_else(|| "application/octet-stream".to_owned());
    let Some(change) = change(&mime, form, size) else { return Ok(Served { path, mime, whole }) };
    let mut key = Sha256::new();
    key.update(path.as_os_str().as_encoded_bytes());
    key.update(format!("{change:?} {:?} {}", data.modified().ok(), data.len()));
    let name: String = key.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    let made = app.paths.cache.join(name).with_extension(change.extension());
    if !tokio::fs::try_exists(&made).await.unwrap_or(false) {
        convert(&path, &made, change).await?;
    }
    Ok(Served { path: made, mime: change.mime().to_owned(), whole })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// Its format, and the longest side in pixels.
    Picture(Format, Option<u32>),
    Sound,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    Jpeg,
    Png,
}

impl Change {
    fn extension(self) -> &'static str {
        match self {
            Self::Picture(Format::Jpeg, _) => "jpg",
            Self::Picture(Format::Png, _) => "png",
            Self::Sound => "m4a",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Picture(Format::Jpeg, _) => "image/jpeg",
            Self::Picture(Format::Png, _) => "image/png",
            Self::Sound => "audio/mp4",
        }
    }
}

fn change(mime: &str, form: Form, size: Option<u32>) -> Option<Change> {
    let size = size.map(|size| size.clamp(16, 4096));
    let mime = mime.to_ascii_lowercase();
    match &*mime {
        // These keep what is see-through. A moving one stands still when it is made smaller.
        "image/png" | "image/gif" | "image/webp" => size.map(|size| Change::Picture(Format::Png, Some(size))),
        "image/jpeg" => size.map(|size| Change::Picture(Format::Jpeg, Some(size))),
        "image/svg+xml" => None,
        // Stickers are HEIC with a see-through edge.
        "image/heics" | "image/heic-sequence" if form == Form::Web || size.is_some() => {
            Some(Change::Picture(Format::Png, size))
        }
        _ if mime.starts_with("image/") && (form == Form::Web || size.is_some()) => {
            Some(Change::Picture(Format::Jpeg, size))
        }
        "audio/x-caf" | "audio/caf" | "audio/amr" | "audio/x-m4a-protected" if form == Form::Web => Some(Change::Sound),
        _ => None,
    }
}

/// The longest one conversion may take.
const CONVERSION: Duration = Duration::from_secs(60);

async fn convert(from: &Path, to: &Path, change: Change) -> Result<()> {
    let failed = || Refusal::new(ErrorCode::Failed, "the file could not be converted");
    let _turn = CONVERTING.acquire().await.map_err(|_| failed())?;
    // Under another name until it is whole. The program goes by the extension.
    // A folder for this file alone, so that a converter sees no other. The names do not show in the list of
    // processes, which every account of the Mac can read. On APFS the copy takes no time and no space.
    let work = to.with_file_name(format!("{}.work", uuid::Uuid::new_v4()));
    private_folder(&work).map_err(|_| failed())?;
    let (mut copy, half) = (work.join("original"), work.join("converted").with_extension(change.extension()));
    if let Some(extension) = from.extension() {
        copy.set_extension(extension);
    }
    let converted = tokio::fs::copy(from, &copy).await.is_ok()
        && run(&copy, &half, change).await
        // What a converter leaves there is its own doing, and only a file is wanted.
        && tokio::fs::symlink_metadata(&half).await.is_ok_and(|data| data.is_file())
        && tokio::fs::rename(&half, to).await.is_ok();
    let _ = tokio::fs::remove_dir_all(&work).await;
    if converted { Ok(()) } else { Err(failed()) }
}

/// The files come from strangers and Petrel can read everything of the owner's, so what opens them gets
/// neither the network nor anything in the home directory outside the folder it works in. sips fails when it
/// cannot write a file right in the temporary folder. What else Apple's decoders use of the system is not
/// documented and changes with it, so that part is not closed.
fn sandboxed(program: &str, folder: &Path) -> Option<Command> {
    let quoted = |path: &Path| Some(format!("{:?}", path.to_str()?));
    let home = std::env::var_os("HOME").map(PathBuf::from)?.canonicalize().ok()?;
    let folder = folder.canonicalize().ok()?;
    let temporary = std::env::temp_dir().canonicalize().ok()?;
    let temporary = temporary.to_str()?.replace('.', "[.]").replace('+', "[+]");
    // The folder with Petrel's own data can be outside the home directory.
    let data = folder.parent()?.parent()?;
    let (home, data, folder) = (quoted(&home)?, quoted(data)?, quoted(&folder)?);
    let rules = format!(
        "(version 1)(allow default)(deny network*)(deny appleevent-send)(deny process-fork)(deny file-write*)\
         (deny file-read* (subpath {home}) (subpath {data}))(allow file-read-metadata)\
         (allow file-write* (regex #\"^{temporary}/[^/]+$\") (literal \"/dev/null\"))\
         (allow file-read* file-write* (subpath {folder}))"
    );
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.arg("-p").arg(rules).arg(program);
    Some(command)
}

async fn run(from: &Path, to: &Path, change: Change) -> bool {
    let program = match change {
        Change::Picture(..) => "/usr/bin/sips",
        Change::Sound => "/usr/bin/afconvert",
    };
    let Some(mut command) = to.parent().and_then(|folder| sandboxed(program, folder)) else { return false };
    match change {
        Change::Picture(format, size) => {
            command.args(["-s", "format", if format == Format::Png { "png" } else { "jpeg" }]);
            if let Some(size) = size {
                command.args(["-Z", &size.to_string()]);
            }
            command.arg(from).arg("--out").arg(to);
        }
        Change::Sound => {
            command.args(["-f", "m4af", "-d", "aac"]).arg(from).arg(to);
        }
    }
    let output = tokio::time::timeout(CONVERSION, command.kill_on_drop(true).output()).await;
    matches!(&output, Ok(Ok(output)) if output.status.success())
}

/// Removes the oldest converted files when there is more than `limit` bytes of them, and the folders of
/// conversions that were cut off.
pub fn trim(folder: &Path, limit: u64) {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut files: Vec<_> = entries
        .filter_map(|entry| {
            let data = entry.metadata().ok()?;
            let modified = data.modified().ok()?;
            if data.is_dir() {
                if modified.elapsed().is_ok_and(|age| age > CONVERSION * 2) {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
                return None;
            }
            Some((modified, data.len(), entry.path()))
        })
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|(_, bytes, _)| bytes).sum();
    for (_, bytes, path) in files {
        if total <= limit {
            return;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_a_browser_cannot_show_is_converted() {
        assert_eq!(change("image/jpeg", Form::Web, None), None);
        assert_eq!(change("image/heic", Form::Original, None), None);
        assert_eq!(change("image/heic", Form::Web, None), Some(Change::Picture(Format::Jpeg, None)));
        assert_eq!(change("image/png", Form::Original, Some(9999)), Some(Change::Picture(Format::Png, Some(4096))));
        assert_eq!(change("audio/x-caf", Form::Web, None), Some(Change::Sound));
        assert_eq!(change("video/quicktime", Form::Web, Some(100)), None);
    }

    #[test]
    fn the_cache_loses_its_oldest_first() {
        let dir = std::env::temp_dir().join(format!("petrel-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(dir.join(name), [0; 10]).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        trim(&dir, 20);
        assert!(!dir.join("a").exists() && dir.join("b").exists() && dir.join("c").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_picture_is_converted_in_the_sandbox_and_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("petrel-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("cache")).unwrap();
        let picture = Path::new("/System/Library/CoreServices/DefaultDesktop.heic");
        let made = dir.join("cache/made.jpg");
        convert(picture, &made, Change::Picture(Format::Jpeg, Some(64))).await.unwrap();
        assert!(std::fs::read(&made).unwrap().starts_with(&[0xff, 0xd8]));
        assert_eq!(std::fs::read_dir(dir.join("cache")).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_converter_cannot_read_the_home_directory() {
        let folder = std::env::temp_dir().join(format!("petrel-test-{}/cache/work", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let home = std::env::var("HOME").unwrap();
        let output = sandboxed("/bin/ls", &folder).unwrap().arg(home).output().await.unwrap();
        assert!(!output.status.success());
    }
}
