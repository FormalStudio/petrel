//! Sleeps until Messages writes to its database, and lets the watcher look.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::app::App;
use crate::watch::Watcher;

/// How long a write can go unseen when the kernel does not tell of it.
const POLL: Duration = Duration::from_secs(1);
/// How long a commit may take to follow its first write. A longer one is found by the poll.
const SETTLE: Duration = Duration::from_millis(100);
/// How often is looked at what is outside the database: pins, contacts.
const LOOK: Duration = Duration::from_secs(10);

pub fn run(app: &Arc<App>) -> Result<()> {
    let mut watcher = Watcher::new(app.open_messages()?, &app.journal)?;
    let mut wake = Wake::new(&app.paths.messages());
    let mut version = None;
    let mut looked: Option<Instant> = None;
    let mut stamp = Vec::new();
    loop {
        if !watcher.is_current() {
            tracing::warn!("the file of the Messages database is another one");
            watcher = Watcher::new(app.open_messages()?, &app.journal)?;
            wake = Wake::new(&app.paths.messages());
            version = None;
        }
        let now = Instant::now();
        let current = watcher.version()?;
        let look = looked.is_none_or(|at| at.elapsed() >= LOOK);
        if version != Some(current) || watcher.is_waiting() || look {
            watcher.tick(&app.journal, now)?;
            version = Some(current);
        } else {
            watcher.confirm(&app.journal)?;
        }
        app.set_settled(watcher.settled(Instant::now()));
        app.tell_features();
        if look {
            looked = Some(now);
            let seen = app.address_book.stamp();
            if seen != stamp {
                match app.open_messages()?.addresses().and_then(|known| app.address_book.read(&known)) {
                    Ok(book) => {
                        app.set_book(book)?;
                        stamp = seen;
                    }
                    Err(error) => tracing::warn!(%error, "the address book could not be read"),
                }
            }
            app.ready.notify_one();
        }
        if wake.wait(if watcher.is_waiting() { Duration::from_millis(200) } else { POLL }) {
            // The file is written a moment before the commit can be read.
            let end = Instant::now() + SETTLE;
            while version == Some(watcher.version()?) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Every write of a database in WAL mode goes to the file beside it.
struct Wake {
    path: PathBuf,
    #[cfg(target_os = "macos")]
    queue: Option<kernel::Queue>,
}

impl Wake {
    fn new(database: &Path) -> Self {
        Self {
            path: database.with_extension("db-wal"),
            #[cfg(target_os = "macos")]
            queue: None,
        }
    }

    /// Whether there was a write.
    #[cfg(target_os = "macos")]
    fn wait(&mut self, limit: Duration) -> bool {
        if self.queue.is_none() {
            self.queue = kernel::Queue::new(&self.path).ok();
            if self.queue.is_some() {
                // Something may have been written before the queue was there.
                return true;
            }
        }
        match self.queue.as_ref().map(|queue| queue.wait(limit)) {
            Some(Ok(kernel::Woken::Written)) => return true,
            Some(Ok(kernel::Woken::Timeout)) => {}
            Some(Ok(kernel::Woken::Gone)) | Some(Err(_)) => self.queue = None,
            None => std::thread::sleep(limit),
        }
        false
    }

    #[cfg(not(target_os = "macos"))]
    fn wait(&mut self, limit: Duration) -> bool {
        // Only the tests run here.
        let modified = |path: &Path| std::fs::metadata(path).and_then(|data| Ok((data.modified()?, data.len()))).ok();
        let before = modified(&self.path);
        let end = Instant::now() + limit;
        while Instant::now() < end && modified(&self.path) == before {
            std::thread::sleep(Duration::from_millis(5));
        }
        modified(&self.path) != before
    }
}

#[cfg(target_os = "macos")]
mod kernel {
    use std::fs::File;
    use std::io::{Error, Result};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::time::Duration;

    pub enum Woken {
        Written,
        /// The file was replaced, and this is still the old one.
        Gone,
        Timeout,
    }

    pub struct Queue {
        queue: OwnedFd,
        _file: File,
    }

    const GONE: u32 = libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;

    impl Queue {
        pub fn new(path: &Path) -> Result<Self> {
            let file = File::open(path)?;
            // SAFETY: kqueue takes nothing, and its result is checked before it is owned.
            let queue = unsafe {
                let queue = libc::kqueue();
                if queue < 0 {
                    return Err(Error::last_os_error());
                }
                OwnedFd::from_raw_fd(queue)
            };
            let change = libc::kevent {
                ident: file.as_raw_fd() as usize,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB | GONE,
                data: 0,
                udata: null_mut(),
            };
            // SAFETY: one change is passed with the count one, and no room for events with the count zero.
            if unsafe { libc::kevent(queue.as_raw_fd(), &change, 1, null_mut(), 0, null()) } < 0 {
                return Err(Error::last_os_error());
            }
            Ok(Self { queue, _file: file })
        }

        pub fn wait(&self, limit: Duration) -> Result<Woken> {
            let limit = libc::timespec { tv_sec: limit.as_secs() as _, tv_nsec: limit.subsec_nanos() as _ };
            // SAFETY: all zero is a valid kevent.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            // SAFETY: there is room for one event, which is the count passed.
            match unsafe { libc::kevent(self.queue.as_raw_fd(), null(), 0, &mut event, 1, &limit) } {
                0 => Ok(Woken::Timeout),
                1 if event.fflags & GONE != 0 => Ok(Woken::Gone),
                1 => Ok(Woken::Written),
                _ => Err(Error::last_os_error()),
            }
        }
    }
}
