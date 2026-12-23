//! Reads the names, addresses and photos of the Mac's address book.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use petrel_proto::Contact;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

#[derive(Default)]
pub struct Book {
    pub contacts: Vec<Contact>,
    pub tag: u64,
}

pub struct AddressBook {
    folder: PathBuf,
}

/// How many last digits tell a phone number apart, whatever way its country is written.
const TELLING: usize = 9;

impl AddressBook {
    pub fn new(home: &Path) -> Self {
        Self { folder: home.join("Library/Application Support/AddressBook") }
    }

    /// One database per account, and one for what is only on this Mac.
    fn databases(&self) -> Vec<PathBuf> {
        let sources = std::fs::read_dir(self.folder.join("Sources")).into_iter().flatten().flatten();
        let mut found: Vec<PathBuf> = sources.map(|source| source.path()).chain([self.folder.clone()]).collect();
        found.sort();
        found.into_iter().map(|folder| folder.join("AddressBook-v22.abcddb")).filter(|path| path.is_file()).collect()
    }

    /// Changes when the address book was written to.
    pub fn stamp(&self) -> Vec<Option<SystemTime>> {
        let modified = |path: PathBuf| std::fs::metadata(path).and_then(|data| data.modified()).ok();
        self.databases()
            .into_iter()
            .flat_map(|path| [modified(path.with_extension("abcddb-wal")), modified(path)])
            .collect()
    }

    /// `known` are the addresses Messages has seen. A number that is one of them gets its spelling.
    pub fn read(&self, known: &HashSet<String>) -> rusqlite::Result<Book> {
        let ends: HashMap<String, &String> =
            known.iter().filter_map(|address| Some((ending(address)?, address))).collect();
        let mut contacts: Vec<Contact> = Vec::new();
        for path in self.databases() {
            read_into(&path, &ends, &mut contacts)?;
        }
        contacts.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
        let mut hasher = DefaultHasher::new();
        serde_json::to_string(&contacts).unwrap_or_default().hash(&mut hasher);
        Ok(Book { contacts, tag: hasher.finish() })
    }

    pub fn photo(&self, id: &str) -> rusqlite::Result<Option<Vec<u8>>> {
        for path in self.databases() {
            let sql = "SELECT ZTHUMBNAILIMAGEDATA FROM ZABCDRECORD WHERE ZUNIQUEID = ?1";
            let blob: Option<Option<Vec<u8>>> = open(&path)?.query_row(sql, [id], |row| row.get(0)).optional()?;
            match blob.flatten().as_deref() {
                // Core Data puts a mark before a blob: 1 when it follows, 2 for the name of the file it is in.
                Some([1, photo @ ..]) => return Ok(Some(photo.to_vec())),
                Some([2, name @ ..]) => {
                    let name = String::from_utf8_lossy(name);
                    let name = name.trim_end_matches('\0');
                    if name.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-') {
                        let folder = path.with_file_name(".AddressBook-v22_SUPPORT").join("_EXTERNAL_DATA");
                        return Ok(std::fs::read(folder.join(name)).ok());
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(db)
}

fn read_into(path: &Path, ends: &HashMap<String, &String>, contacts: &mut Vec<Contact>) -> rusqlite::Result<()> {
    let db = open(path)?;
    let mut addresses: HashMap<i64, Vec<String>> = HashMap::new();
    let mut statement = db.prepare(
        "SELECT ZOWNER, ZFULLNUMBER, 1 FROM ZABCDPHONENUMBER WHERE ZOWNER IS NOT NULL AND ZFULLNUMBER IS NOT NULL \
         UNION ALL SELECT ZOWNER, ZADDRESS, 0 FROM ZABCDEMAILADDRESS WHERE ZOWNER IS NOT NULL AND ZADDRESS IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?, row.get(2)?)))?;
    for row in rows {
        let (owner, address, phone): (i64, String, bool) = row?;
        let address = if phone { spell(&address, ends) } else { address.trim().to_lowercase() };
        let list = addresses.entry(owner).or_default();
        if !address.is_empty() && !list.contains(&address) {
            list.push(address);
        }
    }
    let mut statement = db.prepare(
        "SELECT Z_PK, ZUNIQUEID, ZFIRSTNAME, ZLASTNAME, ZNICKNAME, ZORGANIZATION, ZTHUMBNAILIMAGEDATA \
         FROM ZABCDRECORD WHERE ZUNIQUEID IS NOT NULL",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let Some(addresses) = addresses.remove(&row.get(0)?) else { continue };
        let text =
            |column| row.get::<_, Option<String>>(column).map(|text| text.filter(|text| !text.trim().is_empty()));
        let full = [text(2)?, text(3)?].into_iter().flatten().collect::<Vec<_>>().join(" ");
        let name = if full.is_empty() { text(4)?.or(text(5)?) } else { Some(full) };
        let Some(name) = name else { continue };
        let photo = row.get_ref(6)?.as_blob_or_null()?.map(|blob| {
            let mut hasher = DefaultHasher::new();
            blob.hash(&mut hasher);
            format!("{:x}", hasher.finish())
        });
        contacts.push(Contact { id: row.get(1)?, name, addresses, photo });
    }
    Ok(())
}

fn ending(address: &str) -> Option<String> {
    let digits: String = address.chars().filter(char::is_ascii_digit).collect();
    (!address.contains('@') && digits.len() >= TELLING).then(|| digits[digits.len() - TELLING..].to_owned())
}

/// A phone number the way Messages writes it, as far as that can be known.
fn spell(number: &str, ends: &HashMap<String, &String>) -> String {
    if let Some(known) = ending(number).and_then(|end| ends.get(&end)) {
        return (*known).clone();
    }
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    if let Some(rest) = digits.strip_prefix("00") {
        return format!("+{rest}");
    }
    if number.trim_start().starts_with('+') { format!("+{digits}") } else { digits }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_with_their_addresses_and_photos() {
        let home = std::env::temp_dir().join(format!("petrel-test-{}", uuid::Uuid::new_v4()));
        let book = AddressBook::new(&home);
        let folder = book.folder.join("Sources/A");
        std::fs::create_dir_all(folder.join(".AddressBook-v22_SUPPORT/_EXTERNAL_DATA")).unwrap();
        std::fs::write(folder.join(".AddressBook-v22_SUPPORT/_EXTERNAL_DATA/AB-1"), "outside").unwrap();
        let db = Connection::open(folder.join("AddressBook-v22.abcddb")).unwrap();
        db.execute_batch(
            "CREATE TABLE ZABCDRECORD (Z_PK INTEGER PRIMARY KEY, ZUNIQUEID, ZFIRSTNAME, ZLASTNAME, ZNICKNAME, ZORGANIZATION, ZTHUMBNAILIMAGEDATA BLOB);
             CREATE TABLE ZABCDPHONENUMBER (ZOWNER INTEGER, ZFULLNUMBER);
             CREATE TABLE ZABCDEMAILADDRESS (ZOWNER INTEGER, ZADDRESS);
             INSERT INTO ZABCDRECORD VALUES (1, 'a', 'Ana', 'Díaz', NULL, 'Work', x'0170686f746f'), (2, 'b', NULL, NULL, NULL, 'Bakery', x'0241422d3100'),
                 (3, 'c', 'No', 'Address', NULL, NULL, NULL), (4, 'd', 'Evil', NULL, NULL, NULL, x'022e2e2f61');
             INSERT INTO ZABCDPHONENUMBER VALUES (1, '612 34 56 78'), (1, '+34 612-345-678'), (2, '0044 20 7946 0000'), (4, '123');
             INSERT INTO ZABCDEMAILADDRESS VALUES (1, 'Ana@Example.com');",
        )
        .unwrap();
        let read = book.read(&HashSet::from(["+34612345678".to_owned()])).unwrap();
        let seen: Vec<_> =
            read.contacts.iter().map(|c| (c.name.as_str(), c.addresses.join(" "), c.photo.is_some())).collect();
        assert_eq!(
            seen,
            [
                ("Ana Díaz", "+34612345678 ana@example.com".to_owned(), true),
                ("Bakery", "+442079460000".to_owned(), true),
                ("Evil", "123".to_owned(), true),
            ]
        );
        assert_eq!(book.photo("a").unwrap().unwrap(), b"photo");
        assert_eq!(book.photo("b").unwrap().unwrap(), b"outside");
        assert_eq!(book.photo("d").unwrap(), None);
        std::fs::remove_dir_all(home).unwrap();
    }
}
