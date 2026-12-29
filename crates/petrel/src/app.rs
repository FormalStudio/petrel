//! What the parts of the server share.

use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use petrel_proto::{Contact, ErrorCode, EventBody, Feature, FeatureState, Info, Link, Locations};
use tokio::sync::Notify;

use crate::act::Hands;
use crate::chatdb::ChatDb;
use crate::config::Paths;
use crate::contacts::{AddressBook, Book};
use crate::driver::Refusal;
use crate::findmy::FindMy;
use crate::journal::Journal;
use crate::webhooks::Courier;

pub struct App {
    pub paths: Paths,
    pub journal: Journal,
    pub hands: Hands,
    pub address_book: AddressBook,
    pub macos: String,
    pub token: String,
    pub courier: Courier,
    pub find_my: FindMy,
    /// Something was queued.
    pub outbox: Notify,
    messages: PathBuf,
    readers: Mutex<Vec<ChatDb>>,
    link: RwLock<Link>,
    /// The last row that has no unfinished one before it (`Watcher::settled`).
    settled: AtomicI64,
    /// The first look at the messages and contacts is done.
    pub ready: Notify,
    told: Mutex<Vec<FeatureState>>,
    /// Why nothing can be sent.
    mute: RwLock<Option<String>>,
    book: RwLock<Arc<Book>>,
}

pub type Result<T> = std::result::Result<T, Refusal>;

impl From<rusqlite::Error> for Refusal {
    fn from(error: rusqlite::Error) -> Self {
        tracing::error!(%error, "a database could not be read");
        Self::new(ErrorCode::Internal, "a database on the Mac could not be read")
    }
}

/// The lock of a value that is replaced whole: a panic elsewhere left nothing half done.
macro_rules! get {
    ($lock:expr) => {
        $lock.unwrap_or_else(|poisoned| poisoned.into_inner())
    };
}

impl App {
    pub fn new(
        paths: Paths,
        journal: Journal,
        hands: Hands,
        token: String,
        macos: String,
        courier: Courier,
    ) -> Arc<Self> {
        Arc::new(Self {
            messages: paths.messages(),
            address_book: AddressBook::new(&paths.home),
            paths,
            journal,
            hands,
            macos,
            token,
            courier,
            find_my: FindMy::default(),
            outbox: Notify::new(),
            readers: Mutex::default(),
            link: RwLock::default(),
            settled: AtomicI64::new(i64::MAX),
            ready: Notify::new(),
            told: Mutex::default(),
            mute: RwLock::default(),
            book: RwLock::default(),
        })
    }

    pub fn open_messages(&self) -> rusqlite::Result<ChatDb> {
        ChatDb::open(&self.messages, &self.paths.home)
    }

    /// Reads the Messages database on a thread that may wait.
    pub async fn read<T, F>(self: &Arc<Self>, read: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&ChatDb) -> rusqlite::Result<T> + Send + 'static,
    {
        let app = self.clone();
        let read = tokio::task::spawn_blocking(move || {
            let reader = get!(app.readers.lock()).pop().filter(ChatDb::is_current);
            let reader = reader.map_or_else(|| app.open_messages(), Ok)?;
            let result = reader.snapshot(read);
            // One that failed can be of a database that is gone.
            if result.is_ok() {
                let mut readers = get!(app.readers.lock());
                if readers.len() < 4 {
                    readers.push(reader);
                }
            }
            result
        });
        read.await.map_err(|_| Refusal::new(ErrorCode::Internal, "reading stopped halfway"))?.map_err(Refusal::from)
    }

    pub fn set_settled(&self, row: i64) {
        self.settled.store(row, Ordering::Release);
    }

    /// To be asked before the database is read, so that it has everything up to there.
    pub fn settled(&self) -> i64 {
        self.settled.load(Ordering::Acquire)
    }

    pub fn link(&self) -> Link {
        get!(self.link.read()).clone()
    }

    pub fn set_link(&self, link: Link) {
        if !crate::link::is_same(&self.link(), &link) {
            tracing::info!(connected = ?link.connected, protected = link.protected, "the connection to Apple changed");
            *get!(self.link.write()) = link.clone();
            self.journal.announce(EventBody::Link { link });
        }
    }

    pub fn set_mute(&self, reason: Option<String>) {
        let old = std::mem::replace(&mut *get!(self.mute.write()), reason.clone());
        if old != reason {
            tracing::info!(reason, "whether Messages can be asked to send changed");
        }
    }

    pub fn book(&self) -> Arc<Book> {
        get!(self.book.read()).clone()
    }

    pub fn set_book(&self, book: Book) -> rusqlite::Result<()> {
        let old = std::mem::replace(&mut *get!(self.book.write()), Arc::new(book));
        if old.tag != 0 {
            return self.journal.publish(EventBody::Contacts);
        }
        // The first one is read at every start and is news only to who came before it.
        self.journal.announce(EventBody::Contacts);
        Ok(())
    }

    pub fn locations(&self) -> Locations {
        self.find_my.locations(&self.book().contacts)
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn set_people(&self, people: Vec<crate::findmy::Person>) {
        if let Some(locations) = self.find_my.set_people(people, crate::journal::now(), &self.book().contacts) {
            self.journal.announce(EventBody::Locations { locations });
        }
    }

    pub fn photo(&self, contact: &Contact) -> rusqlite::Result<Option<Vec<u8>>> {
        self.address_book.photo(&contact.id)
    }

    pub async fn info(self: &Arc<Self>) -> Result<Info> {
        let settled = self.settled();
        let (account, row) = self.read(move |db| Ok((db.account()?, db.last_row()?.min(settled)))).await?;
        let (epoch, seq) = self.journal.position()?;
        Ok(Info {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            macos: self.macos.clone(),
            account,
            epoch,
            seq,
            row,
            link: self.link(),
            features: self.features(),
        })
    }

    fn features(&self) -> Vec<FeatureState> {
        let mute = get!(self.mute.read()).clone();
        let on = |feature| FeatureState { feature, available: mute.is_none(), reason: mute.clone() };
        let script = [Feature::SendText, Feature::SendFile, Feature::NewChat, Feature::Schedule].map(on);
        script.into_iter().chain(self.hands.features()).chain(self.find_my.feature()).collect()
    }

    pub fn tell_features(&self) {
        let features = self.features();
        let mut told = get!(self.told.lock());
        if *told != features {
            told.clone_from(&features);
            self.journal.announce(EventBody::Features { features });
        }
    }

    /// Refuses what this Mac cannot do now, with the reason.
    pub fn need(&self, feature: Feature) -> Result<()> {
        match self.features().into_iter().find(|state| state.feature == feature) {
            Some(state) if state.available => Ok(()),
            Some(FeatureState { reason: Some(reason), .. }) => Err(Refusal::new(ErrorCode::Unavailable, reason)),
            _ => Err(Refusal::new(ErrorCode::Unavailable, "this Mac cannot do that")),
        }
    }
}

/// Waits until `done` gives something, looking again every 100 ms.
pub async fn until<T, F, W>(limit: Duration, mut done: F) -> Result<Option<T>>
where
    F: FnMut() -> W,
    W: Future<Output = Result<Option<T>>>,
{
    let end = tokio::time::Instant::now() + limit;
    loop {
        if let Some(found) = done().await? {
            return Ok(Some(found));
        }
        if tokio::time::Instant::now() >= end {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
