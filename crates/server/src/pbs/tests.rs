//! Backups through the interface, without a network. The programs of Proxmox are part of
//! the end-to-end tests.

use super::format::make_blob;
use super::session::{Backup, Reader};
use super::*;
use crate::auth::{self, Role};
use crate::config::Config;
use crate::meta;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tower::ServiceExt;

struct Bench {
    app: Arc<App>,
    disk: Id,
    login: String,
    secret: String,
    _dir: tempfile::TempDir,
}

type Answer = (StatusCode, Vec<u8>);

async fn split(reply: Result<super::api::Reply>) -> Answer {
    let (head, body) = reply.unwrap_or_else(super::api::fail).into_parts();
    (head.status, axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec())
}

fn request(method: &str, path: &str, body: impl Into<Body>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(format!("https://localhost:8007/{path}"))
        .header("content-type", "application/json")
        .body(body.into())
        .unwrap()
}

fn data(answer: &Answer) -> Value {
    assert_eq!(answer.0, StatusCode::OK, "{}", String::from_utf8_lossy(&answer.1));
    serde_json::from_slice::<Value>(&answer.1).unwrap()["data"].take()
}

fn digest(raw: &[u8]) -> Digest {
    Sha256::digest(raw).into()
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { data_dir: dir.path().join("data"), ..Default::default() };
        let app = App::open(config).unwrap();
        let config = crate::storage::StorageConfig::Local { path: dir.path().join("objects") };
        std::fs::create_dir(dir.path().join("objects")).unwrap();
        let (disk, secret) = app
            .db
            .tx(|c| {
                crate::storage::save(c, None, "local", &config, false)?;
                let user = auth::create_user(c, "ann", "x", Role::User)?;
                auth::create_user(c, "bob", "x", Role::User)?;
                let disk = meta::create_disk(c, "vms", user, "local", 40 << 20)?;
                Ok((disk, db::create_token(c, user, "pve")?))
            })
            .unwrap();
        Self { app, disk, login: "ann@pbs!pve".into(), secret, _dir: dir }
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> Answer {
        self.call_as(&format!("{}:{}", self.login, self.secret), method, path, body).await
    }

    async fn call_as(&self, login: &str, method: &str, path: &str, body: Value) -> Answer {
        let mut r = request(method, &format!("api2/json/{path}"), body.to_string());
        let value = format!("PBSAPIToken={login}").parse().unwrap();
        r.headers_mut().insert("authorization", value);
        r.extensions_mut().insert(ConnectInfo::<SocketAddr>("192.0.2.7:1000".parse().unwrap()));
        let router = super::api::router(self.app.clone(), CancellationToken::new());
        split(Ok(router.oneshot(r).await.unwrap())).await
    }

    fn group(&self) -> Group {
        Group { disk: self.disk, ns: String::new(), kind: "vm".into(), name: "100".into() }
    }

    async fn start(&self, time: i64) -> Result<Backup> {
        Backup::new(&self.app, self.group(), time, self.login.clone()).await
    }

    /// Makes a complete backup of an image.
    async fn backup(&self, time: i64, image: &[u8]) {
        let b = self.start(time).await.unwrap();
        upload_image(&b, image, None).await;
        finish(&b, image.len()).await;
    }

    fn objects(&self) -> usize {
        let mut left = vec![self._dir.path().join("objects")];
        let mut count = 0;
        while let Some(path) = left.pop() {
            for entry in std::fs::read_dir(path).unwrap().flatten() {
                if entry.path().is_dir() { left.push(entry.path()) } else { count += 1 }
            }
        }
        count
    }

    fn used(&self) -> u64 {
        self.app.db.read(|c| meta::used_bytes(c, self.disk)).unwrap()
    }
}

async fn send(b: &Backup, method: &str, path: &str, body: impl Into<Body>) -> Answer {
    split(b.answer(request(method, path, body)).await).await
}

async fn upload_chunk(b: &Backup, wid: &Value, raw: &[u8], kind: &str) -> Answer {
    let (blob, digest) = (make_blob(raw), hex::encode(digest(raw)));
    let path = format!(
        "{kind}_chunk?wid={wid}&digest={digest}&size={}&encoded-size={}",
        raw.len(),
        blob.len()
    );
    send(b, "POST", &path, blob).await
}

/// Uploads an image, or only the given chunks of it on top of the last backup.
async fn upload_image(b: &Backup, image: &[u8], changed: Option<(&[usize], &[u8])>) {
    let chunks: Vec<&[u8]> = image.chunks(FIXED as usize).collect();
    let digests: Vec<Digest> = chunks.iter().map(|c| digest(c)).collect();
    let mut path = format!("fixed_index?archive-name=disk.img.fidx&size={}", image.len());
    if let Some((_, old)) = changed {
        let old: Vec<u8> = old.chunks(FIXED as usize).flat_map(digest).collect();
        path += &format!("&reuse-csum={}", hex::encode(digest(&old)));
    }
    let wid = data(&send(b, "POST", &path, "").await);
    let wanted: Vec<usize> = changed.map_or((0..chunks.len()).collect(), |c| c.0.to_vec());
    for &i in &wanted {
        data(&upload_chunk(b, &wid, chunks[i], "fixed").await);
    }
    let list = json!({
        "wid": wid, "digest-list": wanted.iter().map(|i| hex::encode(digests[*i])).collect::<Vec<_>>(),
        "offset-list": wanted.iter().map(|i| *i as u64 * FIXED).collect::<Vec<_>>(),
    });
    data(&send(b, "PUT", "fixed_index", list.to_string()).await);
    let sum = hex::encode(digest(&digests.concat()));
    let path = format!(
        "fixed_close?wid={wid}&chunk-count={}&size={}&csum={sum}",
        wanted.len(),
        image.len()
    );
    data(&send(b, "POST", &path, "").await);
}

const FIXED: u64 = super::format::FIXED_CHUNK;

async fn finish(b: &Backup, size: usize) {
    let manifest = json!({
        "files": [{ "filename": "disk.img.fidx", "crypt-mode": "none", "size": size }],
        "unprotected": { "notes": "first line\nsecond" },
    });
    let blob = make_blob(manifest.to_string().as_bytes());
    let path = format!("blob?file-name=index.json.blob&encoded-size={}", blob.len());
    data(&send(b, "POST", &path, blob).await);
    data(&send(b, "POST", "finish", "").await);
}

fn image(seed: u8, chunks: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..chunks {
        out.extend(std::iter::repeat_n([seed, i as u8, 3, 4], FIXED as usize / 4).flatten());
    }
    out.truncate(out.len() - 1000);
    out
}

#[tokio::test]
async fn a_backup_can_be_listed_and_read() {
    let bench = Bench::new();
    let old = image(1, 3);
    bench.backup(1000, &old).await;
    let list = data(&bench.call("GET", "admin/datastore/vms/snapshots", Value::Null).await);
    assert_eq!(list[0]["backup-time"], 1000);
    assert_eq!(list[0]["comment"], "first line");
    assert_eq!(list[0]["files"][0]["filename"], "disk.img.fidx");
    assert!(bench.used() > old.len() as u64);
    assert_eq!(bench.objects(), 3);

    // The next one sends a single chunk on top of the first.
    let mut new = old.clone();
    new[FIXED as usize + 5] = 99;
    let b = bench.start(2000).await.unwrap();
    assert_eq!(data(&send(&b, "GET", "previous_backup_time", "").await), 1000);
    upload_image(&b, &new, Some((&[1], &old))).await;
    finish(&b, new.len()).await;
    assert_eq!(bench.objects(), 4);

    for (time, expected) in [(1000, &old), (2000, &new)] {
        let (snapshot, lock) = bench
            .app
            .db
            .read(|c| {
                let all = db::group_snapshots(c, &bench.group())?;
                let found = all.into_iter().find(|s| s.time == time).unwrap();
                let lock = lock_snapshot(&bench.app, found.id);
                Ok((found, lock))
            })
            .unwrap();
        let reader = Reader::new(&bench.app, snapshot, lock);
        let first = hex::encode(digest(&expected[..FIXED as usize]));
        let get = async |path: String| split(reader.answer(request("GET", &path, "")).await).await;
        assert_eq!(get(format!("chunk?digest={first}")).await.0, StatusCode::UNAUTHORIZED);
        let index = get("download?file-name=disk.img.fidx".into()).await;
        assert_eq!(index.0, StatusCode::OK);
        let mut out = Vec::new();
        for d in index.1[4096..].chunks(32) {
            let chunk = get(format!("chunk?digest={}", hex::encode(d))).await;
            out.extend(format::open_blob(&chunk.1).unwrap().unwrap());
        }
        assert!(out == **expected, "the image of {time} differs");
        assert_eq!(get("download?file-name=other.fidx".into()).await.0, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn wrong_data_is_refused() {
    let bench = Bench::new();
    let b = bench.start(1000).await.unwrap();
    assert!(bench.start(2000).await.is_err(), "two backups of one machine at a time");
    let wid = data(&send(&b, "POST", "dynamic_index?archive-name=a.didx", "").await);
    let bad = make_blob(b"other data");
    let path =
        format!("dynamic_chunk?wid={wid}&digest={}&size=10&encoded-size=22", "ab".repeat(32));
    assert_eq!(send(&b, "POST", &path, bad).await.0, StatusCode::BAD_REQUEST);
    data(&upload_chunk(&b, &wid, b"hello", "dynamic").await);
    let hello = digest(b"hello");
    let append = |d: Digest, offset: u64| {
        json!({ "wid": wid, "digest-list": [hex::encode(d)], "offset-list": [offset] }).to_string()
    };
    for body in [append([1; 32], 0), append(hello, 3)] {
        assert_eq!(send(&b, "PUT", "dynamic_index", body).await.0, StatusCode::BAD_REQUEST);
    }
    data(&send(&b, "PUT", "dynamic_index", append(hello, 0)).await);
    assert_eq!(send(&b, "POST", "finish", "").await.0, StatusCode::BAD_REQUEST, "still open");
    let path = format!("dynamic_close?wid={wid}&chunk-count=1&size=5&csum={}", "00".repeat(32));
    assert_eq!(send(&b, "POST", &path, "").await.0, StatusCode::BAD_REQUEST, "wrong checksum");
    assert_eq!(send(&b, "POST", "finish", "").await.0, StatusCode::BAD_REQUEST, "no manifest");
    for name in ["../x.blob", "x.txt", "a/b.blob"] {
        let path = format!("blob?file-name={name}&encoded-size=13");
        assert_eq!(send(&b, "POST", &path, make_blob(b"x")).await.0, StatusCode::BAD_REQUEST);
    }
    drop(b);
    bench.backup(1000, &image(1, 1)).await;
    assert!(bench.start(1000).await.is_err(), "the time must be newer");
}

#[tokio::test]
async fn deleted_backups_free_their_chunks() {
    let bench = Bench::new();
    let (a, b) = (image(1, 3), image(2, 3));
    bench.backup(1000, &a).await;
    let one = bench.used();
    bench.backup(2000, &b).await;
    assert_eq!(bench.objects(), 6);
    // The last backup is the base of a running one.
    let running = bench.start(3000).await.unwrap();
    let path = "admin/datastore/vms/snapshots?backup-type=vm&backup-id=100&backup-time=2000";
    assert_eq!(bench.call("DELETE", path, Value::Null).await.0, StatusCode::BAD_REQUEST);
    let wid = data(&send(&running, "POST", "dynamic_index?archive-name=a.didx", "").await);
    data(&upload_chunk(&running, &wid, b"in flight", "dynamic").await);
    let keep = json!({ "backup-type": "vm", "backup-id": "100", "keep-last": 1 });
    let rows = data(&bench.call("POST", "admin/datastore/vms/prune", keep).await);
    assert_eq!((&rows[0]["keep"], &rows[1]["keep"]), (&json!(false), &json!(true)));
    let later = now_secs() + 1;
    assert_eq!(collect_garbage(&bench.app, later).await.unwrap(), 3);
    assert_eq!(bench.objects(), 4, "the chunk of the running backup stays");
    drop(running);
    assert_eq!(collect_garbage(&bench.app, later).await.unwrap(), 1);
    assert_eq!(bench.used(), one);

    // Chunks that wait for their end come back into use.
    let path = path.replace("time=2000", "time=2000&ns=");
    data(&bench.call("DELETE", &path, Value::Null).await);
    find_unused(&bench.app).await.unwrap();
    assert_eq!(bench.used(), 0);
    bench.backup(4000, &b).await;
    assert_eq!(collect_garbage(&bench.app, later).await.unwrap(), 0);
    assert_eq!((bench.used(), bench.objects()), (one, 3));
    let store = bench.app.store_for_disk(bench.disk).unwrap();
    let objects = store.list(&format!("data/{}", bench.disk)).await.unwrap();
    let objects = objects.into_iter().collect();
    assert_eq!(check(&bench.app, bench.disk, &objects, true).await.unwrap(), (3, 0));
}

#[tokio::test]
async fn a_damaged_chunk_is_replaced_by_the_next_backup() {
    let bench = Bench::new();
    let old = image(1, 2);
    bench.backup(1000, &old).await;
    let store = bench.app.store_for_disk(bench.disk).unwrap();
    let key = object_key(bench.disk, &digest(&old[..FIXED as usize]));
    store.put(&key, make_blob(b"rot").into()).await.unwrap();
    let objects = store.list("data").await.unwrap().into_iter().collect();
    assert_eq!(check(&bench.app, bench.disk, &objects, true).await.unwrap(), (2, 1));
    let list = data(&bench.call("GET", "admin/datastore/vms/snapshots", Value::Null).await);
    assert_eq!(list[0]["verification"]["state"], "failed");
    let b = bench.start(2000).await.unwrap();
    assert_eq!(data(&send(&b, "GET", "previous_backup_time", "").await), Value::Null);
    drop(b);
    bench.backup(2000, &old).await;
    assert_eq!(check(&bench.app, bench.disk, &objects, true).await.unwrap(), (2, 0));
}

#[tokio::test]
async fn tokens_open_only_the_disks_of_their_owner() {
    let bench = Bench::new();
    let stores = data(&bench.call("GET", "admin/datastore", Value::Null).await);
    assert_eq!(stores, json!([{ "store": "vms" }]));
    let user = bench.app.db.read(|c| auth::user_by_name(c, "bob")).unwrap();
    let other = bench.app.db.tx(|c| db::create_token(c, user, "bobs")).unwrap();
    let bob = format!("bob@pbs!bobs:{other}");
    let answer = bench.call_as(&bob, "GET", "admin/datastore", Value::Null).await;
    assert_eq!(data(&answer), json!([]));
    let answer = bench.call_as(&bob, "GET", "admin/datastore/vms/status", Value::Null).await;
    assert_eq!(answer.0, StatusCode::BAD_REQUEST);
    for wrong in [
        format!("bob@pbs!pve:{}", bench.secret),
        format!("ann@pbs!pve:{other}"),
        "ann@pbs!pve:".into(),
        "nonsense".into(),
    ] {
        let answer = bench.call_as(&wrong, "GET", "version", Value::Null).await;
        assert_eq!(answer.0, StatusCode::UNAUTHORIZED, "{wrong}");
    }
    for _ in 0..5 {
        bench.call_as("ann@pbs!x:guess", "GET", "version", Value::Null).await;
    }
    let answer = bench.call_as("ann@pbs!x:guess", "GET", "version", Value::Null).await;
    assert_eq!(answer.0, StatusCode::TOO_MANY_REQUESTS);
    data(&bench.call("GET", "version", Value::Null).await);
    let sql = "UPDATE users SET disabled = 1 WHERE name = 'ann'";
    bench.app.db.tx(|c| Ok(c.execute(sql, [])?)).unwrap();
    let answer = bench.call("GET", "version", Value::Null).await;
    assert_eq!(answer.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_full_disk_refuses_chunks() {
    let bench = Bench::new();
    let b = bench.start(1000).await.unwrap();
    let wid = data(&send(&b, "POST", "dynamic_index?archive-name=a.didx", "").await);
    let mut stored = 0;
    let refused = loop {
        let answer = upload_chunk(&b, &wid, &vec![stored as u8; 9 << 20], "dynamic").await;
        if answer.0 != StatusCode::OK {
            break answer;
        }
        stored += 1;
    };
    assert_eq!(
        (stored, String::from_utf8(refused.1).unwrap()),
        (4, "the virtual disk is full".into())
    );
}

#[test]
fn unusual_disk_names_become_valid() {
    let id = Id([0xab; 16]);
    assert_eq!(db::datastore_name(id, "vm-1.x"), "vm-1.x");
    for name in ["Zdjęcia 2", "-x", "żółw", " "] {
        let made = db::datastore_name(id, name);
        assert!(db::is_safe_name(&made) && made.ends_with("-ababab"), "{made}");
    }
}
