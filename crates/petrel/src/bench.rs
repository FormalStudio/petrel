//! Measures the budget of `docs/spec.md` on a copy of the owner's messages. It prints numbers only.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::app::App;
use crate::chatdb::ChatDb;
use crate::config::{Paths, private_folder};
use crate::journal::Journal;

pub fn run(paths: &Paths) -> Result<()> {
    let folder = paths.data.join(format!("bench-{}", uuid::Uuid::new_v4()));
    private_folder(&folder)?;
    let result = measure(paths, &folder);
    std::fs::remove_dir_all(&folder)?;
    result
}

fn measure(paths: &Paths, folder: &Path) -> Result<()> {
    let copy = Paths::at(folder.to_owned(), folder.join("data"))?;
    let messages = copy.messages();
    private_folder(messages.parent().context("the path of the database has no folder")?)?;
    Connection::open_with_flags(paths.messages(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
        .execute("VACUUM INTO ?1", [messages.to_string_lossy()])?;
    let writer = Connection::open(&messages)?;
    writer.pragma_update(None, "journal_mode", "wal")?;
    // Its triggers call functions only Messages has.
    let triggers: Vec<String> = writer
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for name in triggers {
        writer.execute_batch(&format!("DROP TRIGGER \"{}\"", name.replace('"', "\"\"")))?;
    }

    let db = ChatDb::open(&messages, folder)?;
    println!("{} messages, {} chats", db.placed_count()?, db.bare_chats()?.len());
    let sql =
        "SELECT c.guid FROM chat_message_join j JOIN chat c ON c.ROWID = j.chat_id GROUP BY 1 ORDER BY count(*) DESC";
    let busiest: String = writer.query_row(sql, [], |row| row.get(0))?;
    report("sync", 50, 20, || Ok(serde_json::to_vec(&db.snapshot(ChatDb::chats)?)?))?;
    report("a page of 50", 10, 50, || Ok(serde_json::to_vec(&db.before(&busiest, None, 50)?)?))?;
    report("one look of the watcher", 50, 20, || {
        db.digests(2000)?;
        db.placed_count()?;
        db.bare_chats()?;
        Ok(())
    })?;
    let search = crate::chatdb::Search { text: "qqqqqqqq".to_owned(), limit: 50, ..Default::default() };
    report("a search that finds nothing", 500, 3, || Ok(db.search(&search)?))?;

    let near = crate::chatdb::near(copy.messages(), copy.home.clone());
    let hands = crate::act::Hands::new(move || crate::driver::open(Box::new(near.clone())))?;
    let app = App::new(
        copy.clone(),
        Journal::open(&copy.journal())?,
        hands,
        String::new(),
        String::new(),
        crate::webhooks::Courier::new(Vec::new())?,
    );
    let mut frames = app.journal.subscribe();
    let watching = app.clone();
    // It ends with the process.
    std::thread::spawn(move || crate::runner::run(&watching));
    std::thread::sleep(Duration::from_secs(2));
    let chat: i64 = writer.query_row("SELECT ROWID FROM chat WHERE guid = ?1", [&busiest], |row| row.get(0))?;
    let mut n = 0;
    report("a row until its frame", 50, 30, || {
        n += 1;
        writer.execute_batch(&format!(
            "BEGIN; INSERT INTO message (guid, text, date, is_from_me, is_finished) VALUES ('bench-{n}', 'x', {n}, 1, 1); \
             INSERT INTO chat_message_join (chat_id, message_id, message_date) VALUES ({chat}, last_insert_rowid(), {n}); COMMIT;"
        ))?;
        while frames.blocking_recv()?.name != "message" {}
        Ok(())
    })
}

/// Runs it `times` times and prints the median beside its budget, in milliseconds.
fn report<T>(what: &str, budget: u64, times: usize, mut run: impl FnMut() -> Result<T>) -> Result<()> {
    let mut took = Vec::with_capacity(times);
    for _ in 0..times {
        let start = Instant::now();
        let made = run()?;
        took.push(start.elapsed());
        drop(made);
    }
    took.sort();
    let millis = |time: Duration| time.as_secs_f64() * 1000.0;
    let (median, worst) = (millis(took[times / 2]), millis(took[times - 1]));
    let verdict = if median <= budget as f64 { "ok" } else { "over" };
    println!("{what:<30} median {median:>7.2}   worst {worst:>7.2}   budget {budget:>4}   {verdict}");
    Ok(())
}
