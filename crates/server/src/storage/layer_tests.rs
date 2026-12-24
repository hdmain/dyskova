//! Every layer alone, all of them on top of each other, and their faults.

use super::chunker::ChunkerStore;
use super::combine::{AliasStore, CombineStore};
use super::compress::CompressStore;
use super::crypt::CryptStore;
use super::local::LocalStore;
use super::union::{Policy, UnionStore};
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// A folder that can be made to fail or to claim some free space.
struct Shaky {
    inner: LocalStore,
    broken: AtomicBool,
    free: AtomicU64,
}

#[async_trait]
impl Store for Shaky {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        self.check()?;
        self.inner.put(key, data).await
    }
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        self.check()?;
        self.inner.get(key).await
    }
    async fn delete(&self, key: &str) -> Result<()> {
        self.check()?;
        self.inner.delete(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.check()?;
        self.inner.list(prefix).await
    }
    async fn space(&self) -> Result<Option<Space>> {
        let free = self.free.load(Relaxed);
        Ok(Some(Space { total: 1 << 40, free, device: None }))
    }
}

impl Shaky {
    fn check(&self) -> Result<()> {
        if self.broken.load(Relaxed) { bail!("out of order") } else { Ok(()) }
    }
}

struct Folder(tempfile::TempDir);

impl Folder {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn store(&self) -> SharedStore {
        self.shaky(0)
    }
    fn shaky(&self, free: u64) -> Arc<Shaky> {
        Arc::new(Shaky {
            inner: LocalStore::open(&self.0.path().join("s")).unwrap(),
            broken: AtomicBool::new(false),
            free: AtomicU64::new(free),
        })
    }
}

type Layer = fn(SharedStore) -> SharedStore;

fn crypt(inner: SharedStore) -> SharedStore {
    let settings = watch::Sender::new(Arc::new(Settings::default()));
    let vault = Arc::new(crate::vault::tests::vault(1));
    Arc::new(CryptStore { inner, vault, settings: settings.subscribe() })
}

fn chunker(inner: SharedStore) -> SharedStore {
    Arc::new(ChunkerStore { inner, part_size: 1000 })
}

fn compress(inner: SharedStore) -> SharedStore {
    Arc::new(CompressStore { inner, level: 3 })
}

fn random(len: usize) -> Bytes {
    Bytes::copy_from_slice(&dyskova_common::random_bytes::<100_000>()[..len])
}

/// What every storage must be able to do.
async fn exercise(store: &dyn Store) {
    probe(store).await.unwrap();
    let samples: Vec<(String, Bytes)> = [0, 1, 999, 1000, 1001, 2000, 7777]
        .iter()
        .flat_map(|&n| [random(n), Bytes::from(vec![b'a'; n])])
        .enumerate()
        .map(|(i, data)| (format!("data/d{}/{i}", i % 2), data))
        .collect();
    assert!(store.get("data/d0/0").await.unwrap().is_none());
    assert!(store.list("").await.unwrap().is_empty());
    for (key, data) in &samples {
        store.put(key, data.clone()).await.unwrap();
        store.put(key, data.clone()).await.unwrap();
    }
    for (key, data) in &samples {
        assert_eq!(store.get(key).await.unwrap().as_ref(), Some(data), "{key}");
    }
    let mut keys: Vec<_> = samples.iter().map(|(k, _)| k.clone()).collect();
    keys.sort();
    assert_eq!(store.list("").await.unwrap(), keys);
    keys.retain(|k| k.starts_with("data/d1/"));
    assert_eq!(store.list("data/d1").await.unwrap(), keys);
    for (key, _) in &samples {
        store.delete(key).await.unwrap();
        store.delete(key).await.unwrap();
        assert!(store.get(key).await.unwrap().is_none());
    }
    assert!(store.list("").await.unwrap().is_empty());
}

#[tokio::test]
async fn every_layer_works_alone_and_with_encryption() {
    let layers: [(&str, Layer); 4] = [
        ("chunker", chunker),
        ("compress", compress),
        ("alias", |inner| Arc::new(AliasStore { inner, path: "deep/er".into() })),
        ("chunker and compress", |s| chunker(compress(s))),
    ];
    for (name, layer) in layers {
        println!("{name}");
        let (plain, sealed) = (Folder::new(), Folder::new());
        exercise(&*layer(plain.store())).await;
        exercise(&*layer(crypt(sealed.store()))).await;
        for folder in [plain, sealed] {
            let left = folder.store().list("").await.unwrap();
            assert!(left.is_empty(), "{name} leaves {left:?} behind");
        }
    }
    for policy in [Policy::Mfs, Policy::Ff, Policy::All] {
        let folders = [Folder::new(), Folder::new(), Folder::new(), Folder::new()];
        let [a, b, c, d] = folders.each_ref().map(Folder::store);
        exercise(&UnionStore::new(vec![a, b], policy)).await;
        exercise(&UnionStore::new(vec![crypt(c), crypt(d)], policy)).await;
        for folder in folders {
            assert!(folder.store().list("").await.unwrap().is_empty());
        }
    }
    let folders = [Folder::new(), Folder::new()];
    let [a, b] = folders.each_ref().map(Folder::store);
    let folders = BTreeMap::from([("one".into(), a), ("two".into(), crypt(b))]);
    let combined: SharedStore = Arc::new(CombineStore { folders });
    probe(&*combined).await.unwrap();
    for path in ["one", "two", "one/below"] {
        let alias: SharedStore =
            Arc::new(AliasStore { inner: combined.clone(), path: path.into() });
        exercise(&*alias).await;
        exercise(&*chunker(compress(crypt(alias)))).await;
    }
    assert!(combined.put("three/x", Bytes::new()).await.is_err());
}

#[tokio::test]
async fn interrupted_uploads_of_split_objects_are_repaired() {
    let folder = Folder::new();
    let raw = folder.store();
    let store = chunker(raw.clone());
    let data = random(5500);
    store.put("data/x", data.clone()).await.unwrap();
    assert_eq!(raw.list("").await.unwrap().len(), 7);

    // A missing or damaged part makes the object incomplete, not wrong.
    raw.delete("data/x~3").await.unwrap();
    assert!(store.get("data/x").await.unwrap().is_none());
    store.put("data/x", data.clone()).await.unwrap();
    raw.put("data/x~3", random(1000)).await.unwrap();
    assert!(store.get("data/x").await.unwrap().is_none());
    store.put("data/x", data.clone()).await.unwrap();
    assert_eq!(store.get("data/x").await.unwrap().unwrap(), data);

    // Another part size reads old objects.
    let other = ChunkerStore { inner: raw.clone(), part_size: 3000 };
    assert_eq!(other.get("data/x").await.unwrap().unwrap(), data);

    // Parts without a main object are found and deleted.
    raw.delete("data/x").await.unwrap();
    raw.put("data/xy", Bytes::from_static(b"\0other")).await.unwrap();
    assert_eq!(store.list("data").await.unwrap(), ["data/x", "data/xy"]);
    store.delete("data/x").await.unwrap();
    assert_eq!(raw.list("").await.unwrap(), ["data/xy"]);
}

#[tokio::test]
async fn compression_saves_space_only_where_it_helps() {
    let folder = Folder::new();
    let raw = folder.store();
    let store = compress(raw.clone());
    store.put("text", Bytes::from(vec![b'x'; 100_000])).await.unwrap();
    store.put("noise", random(100_000)).await.unwrap();
    let size = async |key: &str| raw.get(key).await.unwrap().unwrap().len();
    assert!(size("text").await < 200);
    assert_eq!(size("noise").await, 100_001);
    raw.put("text", Bytes::from_static(b"\x01damaged")).await.unwrap();
    assert!(store.get("text").await.is_err());
}

#[tokio::test]
async fn a_union_chooses_and_survives_failures() {
    let folders = [Folder::new(), Folder::new()];
    let (a, b) = (folders[0].shaky(1000), folders[1].shaky(5000));
    let union = |policy| UnionStore::new(vec![a.clone(), b.clone()], policy);
    let places = async |key: &str| {
        [&a, &b]
            .map(|s| s.inner.get(key))
            .into_iter()
            .collect::<futures::future::JoinAll<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap().is_some())
            .collect::<Vec<_>>()
    };
    union(Policy::Mfs).put("mfs", random(10)).await.unwrap();
    union(Policy::Ff).put("ff", random(10)).await.unwrap();
    union(Policy::Ff).put("ff-large", random(900)).await.unwrap();
    union(Policy::All).put("all", random(10)).await.unwrap();
    assert_eq!(places("mfs").await, [false, true]);
    assert_eq!(places("ff").await, [true, false]);
    assert_eq!(places("ff-large").await, [false, true]);
    assert_eq!(places("all").await, [true, true]);

    b.broken.store(true, Relaxed);
    union(Policy::Mfs).put("moved", random(10)).await.unwrap();
    assert_eq!(places("moved").await, [true, false]);
    let mirror = union(Policy::All);
    assert!(mirror.put("half", random(10)).await.is_err(), "a missing copy is not confirmed");
    assert!(mirror.get("all").await.unwrap().is_some(), "the other copy is used");
    assert!(mirror.get("mfs").await.is_err(), "unreachable is not the same as missing");
    assert!(mirror.delete("all").await.is_err());
    b.broken.store(false, Relaxed);
    assert_eq!(mirror.space().await.unwrap().unwrap().free, 1000);
    assert_eq!(union(Policy::Mfs).space().await.unwrap().unwrap().free, 6000);
}

#[test]
fn layers_are_only_accepted_in_a_safe_order() {
    let vault = crate::vault::tests::vault(1);
    let v = Some(&vault);
    let on = |s: &str| s.to_owned();
    let local = |p: &str| StorageConfig::Local { path: p.into() };
    let crypt = |s: &str| StorageConfig::Crypt { storage: on(s) };
    let compress = |s: &str| StorageConfig::Compress { storage: on(s), level: 3 };
    let chunker = |s: &str| StorageConfig::Chunker { storage: on(s), part_size: 1 << 20 };
    let alias = |s: &str, path: &str| StorageConfig::Alias { storage: on(s), path: path.into() };
    let union = |s: &[&str]| StorageConfig::Union {
        storages: s.iter().map(|s| on(s)).collect(),
        policy: Policy::All,
    };
    let webdav = StorageConfig::Webdav {
        endpoint: "https://dav.example.com".into(),
        folder: String::new(),
        username: "u".into(),
        password: "p".into(),
    };
    crate::db::Db::in_memory()
        .tx(|c| {
            let add = |name: &str, config: &StorageConfig| save(c, v, name, config, false);
            let refuse = |config: &StorageConfig, why: &str| {
                c.execute_batch("SAVEPOINT attempt").unwrap();
                let error = format!("{:#}", save(c, v, "attempt", config, false).unwrap_err());
                assert!(error.contains(why), "{config:?}: {error}");
                c.execute_batch("ROLLBACK TO attempt; RELEASE attempt").unwrap();
            };
            add("disk", &local("/a"))?;
            add("disk2", &local("/b"))?;
            add("dav", &webdav)?;
            add("safe", &crypt("dav"))?;
            add("small", &compress("safe"))?;
            add("parts", &chunker("small"))?;
            check_for_disk(c, v, "parts")?;
            refuse(&crypt("small"), "wrong order");
            refuse(&crypt("safe"), "wrong order");
            refuse(&compress("parts"), "wrong order");
            refuse(&chunker("nothing"), "does not exist");
            refuse(&StorageConfig::Chunker { storage: on("disk"), part_size: 1 }, "part size");

            // One unencrypted way to an external provider is enough to refuse.
            add("mixed", &union(&["disk", "safe"]))?;
            check_for_disk(c, v, "mixed")?;
            add("leak", &union(&["disk", "dav"]))?;
            assert!(check_for_disk(c, v, "leak").is_err());
            add("closed", &crypt("leak"))?;
            check_for_disk(c, v, "closed")?;
            refuse(&union(&["disk"]), "two different");
            refuse(&union(&["disk", "disk"]), "two different");

            let folders = BTreeMap::from([("x".to_owned(), on("disk")), ("y".into(), on("dav"))]);
            add("tree", &StorageConfig::Combine { folders })?;
            assert!(check_for_disk(c, v, "tree").is_err());
            refuse(&crypt("tree"), "alias");
            refuse(&alias("tree", "z"), "alias");
            refuse(&alias("tree", "../x"), "invalid");
            add("x", &alias("tree", "x/sub"))?;
            // The other folder of the tree is external, and nothing above
            // proves that this alias stays away from it.
            assert!(check_for_disk(c, v, "x").is_err());

            // Changing a storage must not break those above it.
            assert!(save(c, v, "safe", &compress("dav"), true).is_err());
            Ok(())
        })
        .unwrap();
}
