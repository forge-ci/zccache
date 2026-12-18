// Opens hoisted out of the loop, single opens, ownership transfers, a lazy
// `&mut self` owner, non-iterator closures, and an unrelated `_in` sibling.
#![allow(dead_code, unused_variables)]

mod fjall {
    pub struct Database;

    impl Database {
        pub fn open(_path: &str) -> Result<Database, ()> {
            Ok(Database)
        }
    }
}

pub struct MetadataStore {
    db: fjall::Database,
}

impl MetadataStore {
    pub fn open(path: &str) -> Result<MetadataStore, ()> {
        Ok(MetadataStore {
            db: fjall::Database::open(path)?,
        })
    }

    pub fn put(&self, _key: &str) {}
}

/// Opens on first use and keeps the handle: calling it per item reuses it.
struct LazyOwner {
    store: Option<MetadataStore>,
}

impl LazyOwner {
    fn put(&mut self, key: &str) {
        if self.store.is_none() {
            self.store = MetadataStore::open("kv").ok();
        }
        if let Some(store) = &self.store {
            store.put(key);
        }
    }
}

pub mod scan {
    /// `_in` here means "in this directory", not "on this handle".
    pub fn walk(dir: &str) -> usize {
        walk_in("/proc", dir)
    }

    pub fn walk_in(root: &str, dir: &str) -> usize {
        root.len() + dir.len()
    }
}

/// Opens once behind interior mutability, like `SharedState::kv_store`.
struct SharedOwner {
    store: std::sync::OnceLock<std::sync::Arc<MetadataStore>>,
}

impl SharedOwner {
    fn store(&self) -> std::sync::Arc<MetadataStore> {
        std::sync::Arc::clone(
            self.store
                .get_or_init(|| std::sync::Arc::new(MetadataStore::open("kv").unwrap())),
        )
    }
}

/// A helper that reuses the shared owner is not an open either.
fn put_shared(owner: &SharedOwner, key: &str) {
    owner.store().put(key);
}

fn run_once<F: FnOnce()>(f: F) {
    f();
}

fn main() {
    let keys = ["a", "b"];
    let store = MetadataStore::open("kv").unwrap();
    for key in keys {
        store.put(key);
    }
    keys.iter().for_each(|key| store.put(key));

    let mut slot = Some(MetadataStore::open("kv").unwrap());
    for _ in 0..2 {
        let taken = slot.take();
    }

    let mut owner = LazyOwner { store: None };
    for key in keys {
        owner.put(key);
    }

    run_once(|| MetadataStore::open("kv").unwrap().put("once"));

    let shared = SharedOwner {
        store: std::sync::OnceLock::new(),
    };
    for key in keys {
        shared.store().put(key);
        put_shared(&shared, key);
    }
    let handles: Vec<_> = keys.iter().map(|_| shared.store()).collect();

    for key in keys {
        let found = scan::walk(key);
    }
}
