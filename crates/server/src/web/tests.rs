//! Access control of the panel, tested through its HTTP interface.

use super::*;
use crate::config::{Config, Settings};
use axum::body::Body;
use axum::extract::ConnectInfo;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Panel {
    router: Router,
    web: Shared,
    _dir: tempfile::TempDir,
}

/// A signed-in browser.
#[derive(Clone, Default)]
struct Browser {
    cookie: String,
    csrf: String,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

const ADMIN: &str = "a good password";
const USER: &str = "another password";

impl Panel {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { data_dir: dir.path().to_owned(), ..Default::default() };
        let web = Web::new(App::open(config).unwrap(), CancellationToken::new());
        Self { router: router(web.clone(), false), web, _dir: dir }
    }

    fn with_users() -> Self {
        let panel = Self::new();
        for (name, password, role) in [("ann", ADMIN, Role::Admin), ("bob", USER, Role::User)] {
            let hash = auth::hash_password(password).unwrap();
            panel.web.app.db.tx(|c| auth::create_user(c, name, &hash, role)).unwrap();
        }
        panel
    }

    async fn call(&self, who: &Browser, method: &str, path: &str, body: Value) -> Answer {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api{path}"))
            .header("content-type", "application/json")
            .header("cookie", &who.cookie)
            .header(CSRF_HEADER, &who.csrf)
            .body(Body::from(body.to_string()))
            .unwrap();
        let peer: SocketAddr = "192.0.2.7:1000".parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let raw = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let body = serde_json::from_slice(&raw).unwrap_or_default();
        Answer { status: parts.status, headers: parts.headers, body }
    }

    async fn browser(&self, answer: Answer) -> Browser {
        let cookie = answer.headers[header::SET_COOKIE].to_str().unwrap().to_owned();
        for flag in ["__Host-", "; Secure", "; HttpOnly", "; SameSite=Strict"] {
            assert!(cookie.contains(flag), "{flag}");
        }
        let cookie = cookie.split(';').next().unwrap().to_owned();
        let mut browser = Browser { cookie, csrf: String::new() };
        let state = self.call(&browser, "GET", "/state", Value::Null).await;
        browser.csrf = state.body["session"]["csrf"].as_str().unwrap().to_owned();
        browser
    }

    async fn sign_in(&self, name: &str, password: &str) -> Browser {
        let body = json!({ "name": name, "password": password });
        let answer = self.call(&Browser::default(), "POST", "/login", body).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        self.browser(answer).await
    }
}

const ADMIN_ONLY: [(&str, &str); 19] = [
    ("GET", "/users"),
    ("POST", "/users"),
    ("PUT", "/users/00"),
    ("DELETE", "/users/00"),
    ("GET", "/storages"),
    ("POST", "/storages"),
    ("PUT", "/storages/x"),
    ("DELETE", "/storages/x"),
    ("POST", "/storages/x/test"),
    ("GET", "/backups"),
    ("POST", "/backups"),
    ("GET", "/logs"),
    ("GET", "/settings"),
    ("PUT", "/settings"),
    ("GET", "/keys"),
    ("PUT", "/keys"),
    ("POST", "/unlock"),
    ("POST", "/disks"),
    ("DELETE", "/disks/00"),
];

#[tokio::test]
async fn pages_need_the_right_role() {
    let panel = Panel::with_users();
    let nobody = Browser::default();
    let bob = panel.sign_in("bob", USER).await;
    for (method, path) in ADMIN_ONLY {
        let status = panel.call(&nobody, method, path, json!({})).await.status;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        let status = panel.call(&bob, method, path, json!({})).await.status;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    for path in ["/dashboard", "/disks", "/devices"] {
        let status = panel.call(&nobody, "GET", path, Value::Null).await.status;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(panel.call(&bob, "GET", path, Value::Null).await.status, StatusCode::OK);
    }
    let state = panel.call(&nobody, "GET", "/state", Value::Null).await;
    assert!(state.body["session"].is_null() && state.body["version"].is_null());
    assert!(state.headers.contains_key(header::CONTENT_SECURITY_POLICY));
}

#[tokio::test]
async fn people_see_only_their_own_disks_and_devices() {
    let panel = Panel::with_users();
    let (disk, device) = panel
        .web
        .app
        .db
        .tx(|c| {
            let ann = auth::user_by_name(c, "ann")?;
            c.execute("INSERT INTO storages VALUES ('s', 'local', '{}', 0)", [])?;
            let disk = crate::meta::create_disk(c, "private", ann, "s", 1 << 30)?;
            let code = auth::new_pairing_code(c, ann, &[0; 32])?;
            let code = dyskova_common::pairing::PairingCode::decode(&code)?;
            let (device, _) = auth::pair_device(c, &code.secret, "pc", "linux")?.unwrap();
            Ok((disk, device))
        })
        .unwrap();
    let bob = panel.sign_in("bob", USER).await;
    assert_eq!(panel.call(&bob, "GET", "/disks", Value::Null).await.body, json!([]));
    assert_eq!(panel.call(&bob, "GET", "/devices", Value::Null).await.body, json!([]));
    let dashboard = panel.call(&bob, "GET", "/dashboard", Value::Null).await.body;
    assert!(dashboard["storages"].is_null() && dashboard["disks"] == json!([]));
    let trash = format!("/disks/{disk}/trash");
    assert_eq!(panel.call(&bob, "GET", &trash, Value::Null).await.status, StatusCode::NOT_FOUND);
    assert_eq!(panel.call(&bob, "DELETE", &trash, json!({})).await.status, StatusCode::NOT_FOUND);
    let path = format!("/devices/{device}");
    let revoke = json!({ "revoke": true });
    assert!(panel.call(&bob, "PUT", &path, revoke.clone()).await.status.is_client_error());
    let ann_id = panel.web.app.db.read(|c| auth::user_by_name(c, "ann")).unwrap();
    let foreign = json!({ "user": ann_id.to_string() });
    assert_eq!(panel.call(&bob, "POST", "/pairing", foreign).await.status, StatusCode::FORBIDDEN);

    let ann = panel.sign_in("ann", ADMIN).await;
    assert_eq!(panel.call(&ann, "PUT", &path, revoke).await.status, StatusCode::OK);
}

#[tokio::test]
async fn proxmox_tokens_and_backups_belong_to_people() {
    let panel = Panel::with_users();
    let (ann, bob) = (panel.sign_in("ann", ADMIN).await, panel.sign_in("bob", USER).await);
    let (ann_id, backup) = panel
        .web
        .app
        .db
        .tx(|c| {
            let ann = auth::user_by_name(c, "ann")?;
            c.execute("INSERT INTO storages VALUES ('s', 'local', '{}', 0)", [])?;
            let disk = crate::meta::create_disk(c, "private", ann, "s", 1 << 30)?;
            let sql = "INSERT INTO pbs_snapshots (disk, ns, kind, name, time, owner, protected)
                       VALUES (?1, '', 'vm', '100', 1000, 'x', 1)";
            c.execute(sql, [disk.0])?;
            let id = c.last_insert_rowid();
            let raw = crate::pbs::format::make_blob(br#"{"files": []}"#);
            crate::pbs::db::save_file(
                c,
                id,
                &crate::pbs::db::FileRow::blob("index.json.blob", raw),
            )?;
            Ok((ann, id))
        })
        .unwrap();
    let new = |name: &str, user: Option<String>| json!({ "name": name, "user": user });
    let foreign = panel.call(&bob, "POST", "/proxmox/tokens", new("x", Some(ann_id.to_string())));
    assert_eq!(foreign.await.status, StatusCode::FORBIDDEN);
    let made = panel.call(&bob, "POST", "/proxmox/tokens", new("mine", None)).await;
    assert_eq!(made.body["login"], "bob@pbs!mine");
    for bad in ["mine", "MINE", "", "a b", "a!b"] {
        let status = panel.call(&bob, "POST", "/proxmox/tokens", new(bad, None)).await.status;
        assert!(status.is_client_error(), "{bad:?}");
    }
    let made = panel.call(&ann, "POST", "/proxmox/tokens", new("other", None)).await;
    assert_eq!(made.status, StatusCode::OK);

    let page = panel.call(&bob, "GET", "/proxmox", Value::Null).await.body;
    assert_eq!((&page["backups"], &page["datastores"]), (&json!([]), &json!([])));
    assert_eq!(page["tokens"].as_array().unwrap().len(), 1);
    assert!(!page.to_string().contains("secret") && page["enabled"] == json!(false));
    assert_eq!(page["fingerprint"].as_str().unwrap().len(), 95);
    let path = format!("/proxmox/backups/{backup}");
    let change = |protected: bool| json!({ "protected": protected });
    assert!(panel.call(&bob, "PUT", &path, change(false)).await.status.is_client_error());
    assert!(panel.call(&bob, "DELETE", &path, json!({})).await.status.is_client_error());
    let token = panel.call(&bob, "DELETE", "/proxmox/tokens/other", json!({})).await;
    assert!(token.status.is_client_error());

    let page = panel.call(&ann, "GET", "/proxmox", Value::Null).await.body;
    assert_eq!(page["backups"][0]["backup-id"], "100");
    assert!(panel.call(&ann, "DELETE", &path, json!({})).await.status.is_client_error());
    assert_eq!(panel.call(&ann, "PUT", &path, change(false)).await.status, StatusCode::OK);
    assert_eq!(panel.call(&ann, "DELETE", &path, json!({})).await.status, StatusCode::OK);
    let token = panel.call(&ann, "DELETE", "/proxmox/tokens/mine", json!({})).await;
    assert_eq!(token.status, StatusCode::OK);
}

#[test]
fn several_programs_may_create_the_data_folder() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let config = Config { data_dir: dir.path().to_owned(), ..Default::default() };
        let app = App::open(config).unwrap();
        // Fails if the key does not fit the certificate.
        crate::web::tls_config(&app, &[]).unwrap();
        app.fingerprint()
    };
    let found: Vec<_> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8).map(|_| s.spawn(open)).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert!(found.iter().all(|f| *f == found[0]));
}

#[tokio::test]
async fn a_proxy_on_this_computer_reports_the_visitor() {
    let panel = Panel::with_users();
    let attempt = async |peer: &str, visitor: &str| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/login")
            .header("content-type", "application/json")
            .header("cf-connecting-ip", visitor)
            .body(Body::from(json!({ "name": "ann", "password": "wrong" }).to_string()))
            .unwrap();
        request.extensions_mut().insert(ConnectInfo::<SocketAddr>(peer.parse().unwrap()));
        panel.router.clone().oneshot(request).await.unwrap().status()
    };
    let (wrong, blocked) = (StatusCode::UNAUTHORIZED, StatusCode::TOO_MANY_REQUESTS);
    for _ in 0..5 {
        assert_eq!(attempt("127.0.0.1:5", "198.51.100.1").await, wrong);
    }
    assert_eq!(attempt("[::ffff:127.0.0.1]:6", "198.51.100.1").await, blocked);
    assert_eq!(attempt("127.0.0.1:5", "2001:db8::1").await, wrong, "another visitor");
    // Nobody else may choose the address that counts.
    for i in 0..5 {
        assert_eq!(attempt("192.0.2.9:5", &format!("198.51.100.{}", 50 + i)).await, wrong);
    }
    assert_eq!(attempt("192.0.2.9:5", "198.51.100.99").await, blocked);
}

#[tokio::test]
async fn the_web_port_opens_only_offered_services() {
    let panel = Panel::with_users();
    let get = async |service: &str| {
        let mut request =
            Request::builder().uri(format!("/tunnel/{service}")).body(Body::empty()).unwrap();
        request.extensions_mut().insert(ConnectInfo::<SocketAddr>("192.0.2.7:1".parse().unwrap()));
        panel.router.clone().oneshot(request).await.unwrap().status()
    };
    // Without a WebSocket the request is wrong, but the service exists.
    assert_eq!(get("transfer").await, StatusCode::BAD_REQUEST);
    assert_eq!(get("proxmox").await, StatusCode::NOT_FOUND, "off by default");
    assert_eq!(get("other").await, StatusCode::NOT_FOUND);
    let set = |web, pbs| {
        let settings = Settings { web, pbs, ..Default::default() };
        panel.web.app.save_settings(&settings).unwrap();
    };
    set(true, true);
    assert_eq!(get("proxmox").await, StatusCode::BAD_REQUEST);
    set(false, true);
    assert_eq!(get("proxmox").await, StatusCode::NOT_FOUND);
    assert_eq!(get("transfer").await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn changes_need_the_csrf_token() {
    let panel = Panel::with_users();
    let ann = panel.sign_in("ann", ADMIN).await;
    for csrf in ["", "wrong"] {
        let forged = Browser { csrf: csrf.into(), ..ann.clone() };
        let answer = panel.call(&forged, "POST", "/pairing", json!({})).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
    }
    assert_eq!(panel.call(&ann, "POST", "/pairing", json!({})).await.status, StatusCode::OK);
    panel.call(&ann, "POST", "/logout", json!({})).await;
    let after = panel.call(&ann, "GET", "/disks", Value::Null).await;
    assert_eq!(after.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn guessing_passwords_is_stopped() {
    let panel = Panel::with_users();
    let nobody = Browser::default();
    let wrong = json!({ "name": "ann", "password": "wrong" });
    let unknown = json!({ "name": "nobody", "password": "wrong" });
    let a = panel.call(&nobody, "POST", "/login", wrong.clone()).await;
    let b = panel.call(&nobody, "POST", "/login", unknown).await;
    assert_eq!((a.status, &a.body), (b.status, &b.body), "unknown names are not revealed");
    for _ in 0..4 {
        let status = panel.call(&nobody, "POST", "/login", wrong.clone()).await.status;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let right = json!({ "name": "ann", "password": ADMIN });
    let blocked = panel.call(&nobody, "POST", "/login", right).await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(blocked.headers.contains_key(header::RETRY_AFTER));
    panel.sign_in("bob", USER).await;
}

#[tokio::test]
async fn guessing_codes_is_stopped() {
    let panel = Panel::with_users();
    let bob = panel.web.app.db.read(|c| auth::user_by_name(c, "bob")).unwrap();
    panel.web.app.db.tx(|c| auth::set_totp(c, bob, Some(&[7; 20]), 0)).unwrap();
    let nobody = Browser::default();
    let mut attempts = 0;
    loop {
        // The right password alone must not reset the counter.
        for code in ["", "wrong"] {
            let body = json!({ "name": "bob", "password": USER, "code": code });
            let answer = panel.call(&nobody, "POST", "/login", body).await;
            if answer.status == StatusCode::TOO_MANY_REQUESTS {
                return;
            }
            assert!(!answer.headers.contains_key(header::SET_COOKIE));
            attempts += 1;
            assert!(attempts < 10, "nothing stops the guessing");
        }
    }
}

#[tokio::test]
async fn disabled_and_demoted_people_lose_access_at_once() {
    let panel = Panel::with_users();
    let (ann, bob) = (panel.sign_in("ann", ADMIN).await, panel.sign_in("bob", USER).await);
    let list = panel.call(&ann, "GET", "/users", Value::Null).await.body;
    let path = |i: usize| format!("/users/{}", list[i]["id"].as_str().unwrap());
    let off = json!({ "role": "user", "disabled": true });
    let last = panel.call(&ann, "PUT", &path(0), off.clone()).await;
    assert_eq!(last.status, StatusCode::BAD_REQUEST, "the last administrator stays");
    let promote = json!({ "role": "admin", "disabled": false });
    assert_eq!(panel.call(&ann, "PUT", &path(1), promote).await.status, StatusCode::OK);
    assert_eq!(panel.call(&bob, "GET", "/users", Value::Null).await.status, StatusCode::OK);
    assert_eq!(panel.call(&ann, "PUT", &path(1), off).await.status, StatusCode::OK);
    let gone = panel.call(&bob, "GET", "/disks", Value::Null).await;
    assert_eq!(gone.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn setup_needs_the_code_and_the_recovery_key() {
    let panel = Panel::new();
    let nobody = Browser::default();
    let start = |code: &str| {
        json!({ "code": code, "name": "ann", "password": ADMIN, "manual_unlock": false,
                "encryption_password": "encryption password" })
    };
    let bad = panel.call(&nobody, "POST", "/setup/start", start("AAAA")).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let code = setup::code(&panel.web.app).unwrap();
    let shown = panel.call(&nobody, "POST", "/setup/start", start(&code)).await;
    let recovery = shown.body["recovery_key"].as_str().unwrap();
    let finish = |key: &str| json!({ "code": code, "recovery_key": key });
    let bad = panel.call(&nobody, "POST", "/setup/finish", finish("")).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(setup::is_needed(&panel.web.app).unwrap() && !panel.web.app.has_keystore());
    let good = panel.call(&nobody, "POST", "/setup/finish", finish(recovery)).await;
    assert_eq!(good.status, StatusCode::OK);
    let ann = panel.browser(good).await;
    let keys = panel.call(&ann, "GET", "/keys", Value::Null).await.body;
    assert!(keys["id"].is_string() && keys["locked"] == json!(false));
    let again = panel.call(&nobody, "POST", "/setup/start", start(&code)).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
}

/// A panel with a disk of ann that stores its data in a folder.
fn with_disk(size: u64) -> (Panel, tempfile::TempDir, Id) {
    let panel = Panel::with_users();
    let dir = tempfile::tempdir().unwrap();
    let app = &panel.web.app;
    let config = crate::storage::StorageConfig::Local { path: dir.path().to_owned() };
    let make = |c: &rusqlite::Connection| {
        crate::storage::save(c, None, "s", &config, false)?;
        crate::meta::create_disk(c, "data", auth::user_by_name(c, "ann")?, "s", size)
    };
    let disk = app.db.tx(make).unwrap();
    (panel, dir, disk)
}

impl Panel {
    async fn send(&self, method: &str, uri: &str, body: impl Into<Body>) -> (StatusCode, String) {
        let mut request = Request::builder().method(method).uri(uri).body(body.into()).unwrap();
        request.extensions_mut().insert(ConnectInfo::<SocketAddr>("192.0.2.7:1".parse().unwrap()));
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let raw = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(raw.to_vec()).unwrap())
    }

    async fn link(&self, who: &Browser, disk: Id, once: bool) -> String {
        let new = json!({ "disk": disk.to_string(), "folder": "in/box", "valid_secs": 3600,
                          "once": once });
        let made = self.call(who, "POST", "/uploads", new).await;
        assert_eq!(made.status, StatusCode::OK, "{}", made.body);
        assert!(made.body["pin"].as_str().unwrap().starts_with("sha256//"));
        made.body["path"].as_str().unwrap().to_owned()
    }

    /// Paths and contents of all files on a disk.
    async fn files(&self, disk: Id) -> std::collections::BTreeMap<String, Vec<u8>> {
        let (nodes, ..) = self.web.app.db.read(|c| crate::meta::changes(c, disk, 0)).unwrap();
        let mut out = std::collections::BTreeMap::new();
        for file in nodes.iter().filter(|n| n.chunks.is_some()) {
            let (mut path, mut at) = (file.name.clone(), file.parent);
            while let Some(up) = nodes.iter().find(|n| n.id == at && at != Id::ROOT) {
                path = format!("{}/{path}", up.name);
                at = up.parent;
            }
            let mut data = Vec::new();
            for hash in file.chunks.iter().flatten().flatten() {
                data.extend(crate::chunks::load(&self.web.app, disk, *hash).await.unwrap());
            }
            assert_eq!(data.len() as u64, file.size);
            out.insert(path, data);
        }
        out
    }
}

fn archive(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, kind, content) in entries {
        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_entry_type(*kind);
        header.set_mode(0o640);
        header.set_mtime(1000);
        let is_link = kind.is_hard_link() || kind.is_symlink();
        header.set_size(if is_link { 0 } else { content.len() as u64 });
        if is_link {
            header.set_link_name(content).unwrap();
        }
        header.set_cksum();
        tar.append(&header, if is_link { &[][..] } else { content.as_bytes() }).unwrap();
    }
    tar.into_inner().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_takes_one_file() {
    let (panel, _dir, disk) = with_disk(1 << 30);
    let ann = panel.sign_in("ann", ADMIN).await;
    let link = panel.link(&ann, disk, true).await;
    let big: Vec<u8> = (0..9_000_000u32).map(|i| (i / 7) as u8).collect();
    for bad in ["..", "a/../../b", "%2e%2e/x"] {
        let (status, text) = panel.send("PUT", &format!("{link}{bad}"), "x").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {text}");
    }
    let (status, _) = panel.send("PUT", "/up/wrong/a", "x").await;
    assert_eq!(status, StatusCode::GONE);
    let (status, text) = panel.send("PUT", &format!("{link}sub/a%20b.bin"), big.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _) = panel.send("PUT", &format!("{link}second"), "x").await;
    assert_eq!(status, StatusCode::GONE, "it works once");
    assert_eq!(panel.files(disk).await, [("in/box/sub/a b.bin".into(), big)].into());
    let list = panel.call(&ann, "GET", "/uploads", Value::Null).await.body;
    assert_eq!((&list[0]["state"], &list[0]["bytes"]), (&json!("used"), &json!(9_000_000)));
    let secret = link.trim_matches('/').rsplit('/').next().unwrap();
    assert!(!list.to_string().contains(secret));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_overwritten() {
    let (panel, _dir, disk) = with_disk(1 << 30);
    let link = panel.link(&panel.sign_in("ann", ADMIN).await, disk, false).await;
    for text in ["one", "one", "two", ""] {
        assert_eq!(panel.send("PUT", &format!("{link}a.txt"), text).await.0, StatusCode::OK);
    }
    let files = panel.files(disk).await;
    assert_eq!(files.len(), 3, "an equal file is not stored twice: {files:?}");
    assert_eq!(files["in/box/a.txt"], b"one");
    let (status, _) = panel.send("PUT", &format!("{link}a.txt/below"), "x").await;
    assert!(!status.is_success(), "a file is not a folder");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_arrives_as_an_archive() {
    use tar::EntryType as T;
    let (panel, _dir, disk) = with_disk(1 << 30);
    let link = panel.link(&panel.sign_in("ann", ADMIN).await, disk, true).await;
    let raw = archive(&[
        ("./", T::Directory, ""),
        ("./d/", T::Directory, ""),
        ("./d/a", T::Regular, "first"),
        ("/d/same", T::Link, "./d/a"),
        ("d/empty", T::Regular, ""),
        ("../out", T::Regular, "no"),
        ("d/link", T::Symlink, "/etc/passwd"),
    ]);
    let (status, text) = panel.send("PUT", &link, "just text").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(text.contains("not an uncompressed tar archive"), "{text}");
    // Cut off after a complete file, as when tar was stopped.
    let (status, text) = panel.send("PUT", &link, raw[..2560].to_vec()).await;
    assert!(status == StatusCode::BAD_REQUEST && text.contains("too early"), "{status} {text}");
    // Cut off within a file, after its first three bytes.
    let inside = archive(&[("d/", T::Directory, ""), ("d/a", T::Regular, "first")]);
    let (status, text) = panel.send("PUT", &link, inside[..1027].to_vec()).await;
    assert!(status == StatusCode::BAD_REQUEST && text.contains("too early"), "{status} {text}");
    assert_eq!(panel.files(disk).await.len(), 2, "only the complete files of the first attempt");
    let (status, text) = panel.send("PUT", &link, raw).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("3 files") && text.contains("../out") && text.contains("d/link"));
    let file = |name: &str, data: &str| (format!("in/box/d/{name}"), data.as_bytes().to_vec());
    let all = [file("a", "first"), file("same", "first"), file("empty", "")];
    assert_eq!(panel.files(disk).await, all.into(), "nothing twice and nothing outside");
    assert_eq!(panel.send("PUT", &link, "x").await.0, StatusCode::GONE);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_sends_pieces_and_continues() {
    const CHUNK: usize = dyskova_common::CHUNK_SIZE;
    let (panel, _dir, disk) = with_disk(1 << 30);
    let link = panel.link(&panel.sign_in("ann", ADMIN).await, disk, true).await;
    let api = format!("/api{}", link.trim_end_matches('/'));
    let data: Vec<u8> = (0..2 * CHUNK + 5).map(|i| (i / 1000) as u8).collect();
    let new = json!({ "path": "p/x", "size": data.len(), "mtime": 5 });
    let start = async || {
        let mut request = Request::post(format!("{api}/files"))
            .header("content-type", "application/json")
            .body(Body::from(new.to_string()))
            .unwrap();
        request.extensions_mut().insert(ConnectInfo::<SocketAddr>("192.0.2.7:1".parse().unwrap()));
        let answer = panel.router.clone().oneshot(request).await.unwrap();
        let raw = axum::body::to_bytes(answer.into_body(), 1 << 20).await.unwrap();
        serde_json::from_slice::<Value>(&raw).unwrap()
    };
    let first = start().await;
    let file = format!("{api}/files/{}", first["file"].as_str().unwrap());
    let put = async |at: usize, part: &[u8]| {
        panel.send("PUT", &format!("{file}/{at}"), part.to_vec()).await.0
    };
    let bad = StatusCode::BAD_REQUEST;
    assert_eq!(put(1, &data[CHUNK..2 * CHUNK]).await, bad, "a gap");
    assert_eq!(put(0, &data[..100]).await, bad, "too short");
    assert_eq!(put(0, &data[..CHUNK]).await, StatusCode::OK);
    assert_eq!(panel.send("POST", &file, "").await.0, bad, "not complete");
    // Unfinished data is not garbage.
    let app = &panel.web.app;
    let settings = Settings { gc_grace_secs: 0, ..Default::default() };
    app.save_settings(&settings).unwrap();
    crate::chunks::maintenance(app).await.unwrap();
    assert_eq!(start().await, json!({ "file": first["file"], "next": 1 }));
    assert_eq!(put(1, &data[CHUNK..]).await, StatusCode::OK);
    assert_eq!(put(3, b"more").await, bad, "too long");
    assert_eq!(panel.send("POST", &file, "").await.0, StatusCode::OK);
    assert_eq!(panel.files(disk).await, [("in/box/p/x".into(), data)].into());
    assert_eq!(panel.send("POST", &api, "").await.0, StatusCode::OK);
    assert_eq!(panel.send("GET", &api, "").await.0, StatusCode::GONE);
}

#[tokio::test(flavor = "multi_thread")]
async fn links_respect_room_access_and_owners() {
    let (panel, _dir, disk) = with_disk(5 << 20);
    let (ann, bob) = (panel.sign_in("ann", ADMIN).await, panel.sign_in("bob", USER).await);
    let app = &panel.web.app;
    let new = json!({ "disk": disk.to_string(), "folder": "", "valid_secs": 60, "once": true });
    let refused = panel.call(&bob, "POST", "/uploads", new.clone()).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "not a disk of bob");
    let share = |c: &rusqlite::Connection| {
        c.execute(
            "INSERT INTO disk_access VALUES (?1, ?2)",
            [disk.0, auth::user_by_name(c, "bob")?.0],
        )?;
        Ok(())
    };
    app.db.tx(share).unwrap();
    let link = panel.link(&bob, disk, false).await;
    let ann_link = panel.link(&ann, disk, true).await;
    let (status, _) = panel.send("PUT", &format!("{link}big"), vec![1; 6 << 20]).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(panel.send("PUT", &format!("{link}ok"), vec![1; 5 << 20]).await.0, StatusCode::OK);
    let rows =
        |sql: &str| app.db.read(|c| Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?)).unwrap();
    assert_eq!(rows("SELECT COUNT(*) FROM upload_files"), 0, "nothing stays behind");

    let list = panel.call(&bob, "GET", "/uploads", Value::Null).await.body;
    assert_eq!(list.as_array().unwrap().len(), 1, "only his own");
    let all = panel.call(&ann, "GET", "/uploads", Value::Null).await.body;
    let foreign = all.as_array().unwrap().iter().find(|l| l["user"] == "ann").unwrap();
    let path = format!("/uploads/{}", foreign["id"].as_str().unwrap());
    assert!(panel.call(&bob, "DELETE", &path, json!({})).await.status.is_client_error());
    assert_eq!(panel.call(&ann, "DELETE", &path, json!({})).await.status, StatusCode::OK);
    assert_eq!(panel.send("PUT", &format!("{ann_link}x"), "").await.0, StatusCode::GONE);

    app.db.tx(|c| Ok(c.execute("DELETE FROM disk_access", [])?)).unwrap();
    assert_eq!(panel.send("PUT", &format!("{link}x"), "").await.0, StatusCode::GONE, "no access");
    app.db.tx(share).unwrap();
    assert_eq!(panel.send("PUT", &format!("{link}x"), "").await.0, StatusCode::OK);
    app.db.tx(|c| Ok(c.execute("UPDATE upload_links SET expires_at = 1", [])?)).unwrap();
    assert_eq!(panel.send("PUT", &format!("{link}y"), "").await.0, StatusCode::GONE, "expired");
    crate::chunks::maintenance(app).await.unwrap();
    assert_eq!(rows("SELECT COUNT(*) FROM upload_links"), 0, "old links are forgotten");
}
