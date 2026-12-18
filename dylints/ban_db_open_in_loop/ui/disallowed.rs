// Every shape of a per-iteration open: the handle constructor itself, an owner
// wrapping it, a `f` with an `f_in` sibling, iterator closures, and local
// helpers reaching an open through one or two calls.
#![allow(dead_code, unused_variables)]

mod fjall {
    pub struct Database;

    impl Database {
        pub fn open(_path: &str) -> Result<Database, ()> {
            Ok(Database)
        }
    }
}

mod rusqlite {
    pub struct Connection;

    impl Connection {
        pub fn open(_path: &str) -> Result<Connection, ()> {
            Ok(Connection)
        }
    }
}

/// Models `FjallMetadataStore`: owns the database through a field.
pub struct MetadataStore {
    db: fjall::Database,
}

impl MetadataStore {
    pub fn open(path: &str) -> std::io::Result<MetadataStore> {
        let db = fjall::Database::open(path).map_err(|()| std::io::Error::other("open"))?;
        Ok(MetadataStore { db })
    }

    pub fn put(&self, _key: &str) {}
}

pub mod index {
    pub fn record(path: &str, key: &str) {
        record_in(&super::MetadataStore::open(path).unwrap(), key);
    }

    pub fn record_in(store: &super::MetadataStore, _key: &str) {}
}

fn record_one(path: &str, key: &str) {
    MetadataStore::open(path).unwrap().put(key);
}

fn record_through_two_helpers(path: &str, key: &str) {
    record_one(path, key);
}

fn main() {
    let keys = ["a", "b"];
    for key in keys {
        let db = fjall::Database::open("kv");
        let conn = rusqlite::Connection::open("state.db");
        MetadataStore::open("kv").unwrap().put(key);
        index::record("kv", key);
    }
    let mut remaining = 2;
    while remaining > 0 {
        record_one("kv", "k");
        remaining -= 1;
    }
    loop {
        record_through_two_helpers("kv", "k");
        break;
    }
    keys.iter().for_each(|key| MetadataStore::open("kv").unwrap().put(key));
    let opened: Vec<_> = keys.iter().map(|_| fjall::Database::open("kv")).collect();
}
