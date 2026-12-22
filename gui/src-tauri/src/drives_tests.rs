use super::*;
use std::cell::RefCell;
use std::collections::BTreeMap;

#[test]
fn ssh_alias_can_be_saved_without_manual_user_or_key_and_edited() {
    let input = |enabled| {
        json(serde_json::json!({
            "type": "sftp", "useSshConfig": enabled, "host": "sfa3", "port": 22,
            "username": "", "password": "", "privateKey": "", "keyPassphrase": "",
            "root": "/", "knownHosts": ""
        }))
    };
    let mut pending = Vec::new();
    assert!(build_backend("alias", input(false), &mut pending).is_err());
    let backend = build_backend("alias", input(true), &mut pending).unwrap();
    assert!(pending.is_empty());
    let encoded = toml::to_string(&backend).unwrap();
    assert_eq!(toml::from_str::<BackendConfig>(&encoded).unwrap(), backend);
    let mut fields = connection::connection_fields(&backend);
    fields.insert("host".into(), "other-alias".into());
    let edited = connection::edited_backend(&backend, &fields).unwrap();
    let BackendConfig::Sftp(c) = edited else {
        panic!()
    };
    assert!(c.use_ssh_config);
    assert_eq!(c.host, "other-alias");
    fields.insert("useSshConfig".into(), "false".into());
    assert!(connection::edited_backend(&backend, &fields).is_err());
    let legacy = encoded.replace("use_ssh_config = true\n", "");
    let BackendConfig::Sftp(c) = toml::from_str::<BackendConfig>(&legacy).unwrap() else {
        panic!()
    };
    assert!(!c.use_ssh_config);
    assert!(!c.ssh_shell);
    fields.insert("useSshConfig".into(), "true".into());
    fields.insert("sshShell".into(), "true".into());
    let shell = connection::edited_backend(&backend, &fields).unwrap();
    let BackendConfig::Sftp(c) = &shell else {
        panic!()
    };
    assert!(c.ssh_shell);
    let encoded = toml::to_string(&shell).unwrap();
    assert_eq!(toml::from_str::<BackendConfig>(&encoded).unwrap(), shell);
}

#[test]
fn ftp_certificate_pin_roundtrips_and_rejects_plaintext() {
    let input = |tls: &str, pin: Option<&str>| -> BackendInput {
        json(serde_json::json!({
            "type": "ftp", "host": "ftp.example.com", "port": 21,
            "username": "anonymous", "password": null, "tls": tls,
            "encoding": "utf-8", "root": "/", "pinnedCertSha256": pin
        }))
    };
    let mut pending = Vec::new();
    let pin = "ab:".repeat(32);
    let backend = build_backend("ftp", input("explicit", Some(&pin)), &mut pending).unwrap();
    let BackendConfig::Ftp(cfg) = &backend else {
        panic!()
    };
    assert_eq!(
        cfg.pinned_cert_sha256.as_deref(),
        Some("AB".repeat(32).as_str())
    );
    let mut fields = connection::connection_fields(&backend);
    assert_eq!(fields["pinnedCertSha256"], "AB".repeat(32));
    fields.insert("pinnedCertSha256".into(), "CD".repeat(32));
    let edited = connection::edited_backend(&backend, &fields).unwrap();
    let BackendConfig::Ftp(edited) = edited else {
        panic!()
    };
    assert_eq!(edited.pinned_cert_sha256, Some("CD".repeat(32)));
    assert!(build_backend("ftp", input("none", Some(&pin)), &mut pending).is_err());
    assert!(build_backend("ftp", input("explicit", Some("invalid")), &mut pending).is_err());
    fields.insert("tls".into(), "none".into());
    assert!(connection::edited_backend(&backend, &fields).is_err());
    fields.insert("pinnedCertSha256".into(), String::new());
    assert!(connection::edited_backend(&backend, &fields).is_ok());
    let BackendConfig::Ftp(legacy) =
        build_backend("ftp", input("explicit", None), &mut pending).unwrap()
    else {
        panic!()
    };
    assert!(legacy.pinned_cert_sha256.is_none());
}

const PW: &str = "pw-Very$ecret-7";

/// 메모리 저장소. `fail_on` 대상을 저장하려 하면 실패합니다.
#[derive(Default)]
struct MemStore {
    items: RefCell<BTreeMap<String, String>>,
    fail_on: Option<&'static str>,
}

impl SecretStore for MemStore {
    fn set(&self, target: &str, value: &SecretString) -> Result<()> {
        if self.fail_on == Some(target) {
            return Err(Error::Config("저장 실패(테스트)".into()));
        }
        self.items
            .borrow_mut()
            .insert(target.into(), value.expose_secret().into());
        Ok(())
    }
    fn delete(&self, target: &str) -> Result<()> {
        self.items
            .borrow_mut()
            .remove(target)
            .map(drop)
            .ok_or(Error::NotFound)
    }
    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .items
            .borrow()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
}

fn json<T: serde::de::DeserializeOwned>(v: serde_json::Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn webdav_input(id: &str, mp: &str) -> NewDrive {
    json(serde_json::json!({
        "id": id,
        "label": "NAS",
        "mountPoint": mp,
        "readOnly": false,
        "autoMount": true,
        "proxy": { "url": "socks5h://proxy.example.com:1080", "username": "pu", "password": PW },
        "backend": {
            "type": "webdav",
            "url": "https://dav.example.com/remote.php/dav/files/me/",
            "username": "me",
            "password": PW,
            "pinnedCertSha256": ""
        }
    }))
}

#[test]
fn validates_ids_labels_and_mount_points() {
    for ok in ["nas", "a-b_1", "X"] {
        check_id(ok).unwrap();
    }
    for bad in ["", "../x", "a b", "드라이브", &"a".repeat(33)] {
        assert!(check_id(bad).is_err(), "{bad}");
    }
    assert_eq!(check_label("  NAS ").unwrap(), "NAS");
    assert!(check_label(" ").is_err());
    assert!(check_label("a\u{7}b").is_err());
    assert!(check_label(&"가".repeat(33)).is_err());

    assert_eq!(normalize_mount_point("w:").unwrap(), "W:");
    assert_eq!(
        normalize_mount_point(r"C:\Mounts\nas").unwrap(),
        r"C:\Mounts\nas"
    );
    for bad in [
        "W",
        "1:",
        "relative",
        r"\\server\share",
        "//server/share",
        "",
    ] {
        assert!(normalize_mount_point(bad).is_err(), "{bad}");
    }
}

#[test]
fn validates_urls_and_hosts() {
    let web = ["https", "http"];
    check_url("URL", "https://dav.example.com/", &web).unwrap();
    check_url("URL", "HTTP://dav.example.com:8080/x", &web).unwrap();
    for bad in [
        "ftp://dav.example.com/",
        "file:///C:/x",
        "javascript:alert(1)",
        "https://",
        "https://user:pw@dav.example.com/",
        "https://dav.example.com/a b",
        "dav.example.com",
    ] {
        assert!(check_url("URL", bad, &web).is_err(), "{bad}");
    }
    check_host("sftp.example.com").unwrap();
    check_host("[::1]").unwrap();
    for bad in ["", "a b", "host/x", "u@host"] {
        assert!(check_host(bad).is_err(), "{bad}");
    }
}

#[test]
fn rejects_unknown_fields_and_bad_backend_values() {
    // 모르는 칸은 받지 않습니다(설정에 엉뚱한 값이 섞이지 않게).
    let r: std::result::Result<NewDrive, _> = serde_json::from_value(serde_json::json!({
        "id": "x", "label": "x", "mountPoint": "X:", "readOnly": false, "autoMount": false,
        "proxy": null, "backend": { "type": "local", "root": "C:\\", "extra": 1 }
    }));
    assert!(r.is_err());

    let mut p = Vec::new();
    let s3 = |bucket: &str, secret: &str| -> BackendInput {
        json(serde_json::json!({
            "type": "s3", "endpoint": "https://s3.example.com", "region": "us-east-1",
            "bucket": bucket, "prefix": "/photos/", "accessKeyId": "AKIAEXAMPLE",
            "secretAccessKey": secret, "pathStyle": true
        }))
    };
    assert!(build_backend("b", s3("Bad_Bucket", PW), &mut p).is_err());
    assert!(build_backend("b", s3("bkt", ""), &mut p).is_err());
    let BackendConfig::S3(c) = build_backend("b", s3("bkt", PW), &mut p).unwrap() else {
        panic!()
    };
    assert_eq!(c.prefix, "photos/");

    let sftp: BackendInput = json(serde_json::json!({
        "type": "sftp", "host": "sftp.example.com", "port": 22, "username": "me",
        "password": "", "privateKey": "", "keyPassphrase": "", "root": "/", "knownHosts": ""
    }));
    // 암호와 개인키가 모두 없으면 거부합니다.
    assert!(build_backend("s", sftp, &mut p).is_err());

    let dav = |pin: &str| -> BackendInput {
        json(serde_json::json!({
            "type": "webdav", "url": "https://dav.example.com/", "username": null,
            "password": null, "pinnedCertSha256": pin
        }))
    };
    assert!(build_backend("w", dav("zz"), &mut p).is_err());
    let BackendConfig::Webdav(w) = build_backend("w", dav(&"ab:".repeat(32)), &mut p).unwrap()
    else {
        panic!()
    };
    assert_eq!(w.pinned_cert_sha256.unwrap(), "AB".repeat(32));
}

#[test]
fn add_stores_secrets_as_references_only() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let store = MemStore::default();
    add_drive(&cfg_path, &store, webdav_input("nas", "w:")).unwrap();

    let text = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        !text.contains(PW),
        "설정 파일에 비밀 값이 들어가면 안 됩니다"
    );
    let cfg = Config::load(&cfg_path).unwrap();
    let d = cfg.drive("nas").unwrap();
    assert_eq!(d.mount_point, "W:");
    assert!(d.auto_mount);
    let BackendConfig::Webdav(w) = &d.backend else {
        panic!()
    };
    assert_eq!(
        w.password,
        Some(SecretSource::Credential {
            target: "ExpanDrv/nas/password".into()
        })
    );
    assert_eq!(
        store.list("ExpanDrv/nas/").unwrap(),
        ["ExpanDrv/nas/password", "ExpanDrv/nas/proxy_password"]
    );
    assert_eq!(store.items.borrow()["ExpanDrv/nas/password"], PW);

    // 화면으로 돌려보내는 정보에도 값은 없습니다.
    let detail = drive_detail(d, &store.list("ExpanDrv/nas/").unwrap());
    let out = serde_json::to_string(&detail).unwrap();
    assert!(!out.contains(PW));
    assert!(detail.secrets.iter().all(|s| s.stored));
    assert_eq!(
        format!("{:?}", Secret(SecretString::from(PW))),
        "Secret(***)"
    );

    // 같은 id나 같은 마운트 지점은 거부하고 아무것도 저장하지 않습니다.
    let store2 = MemStore::default();
    assert!(add_drive(&cfg_path, &store2, webdav_input("nas", "V:")).is_err());
    assert!(add_drive(&cfg_path, &store2, webdav_input("nas2", "W:")).is_err());
    assert!(store2.items.borrow().is_empty());
}

#[test]
fn add_rolls_back_secrets_when_saving_fails() {
    let dir = tempfile::tempdir().unwrap();
    // 상위 경로가 파일이라 설정을 저장할 수 없습니다.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "").unwrap();
    let store = MemStore::default();
    assert!(
        add_drive(
            &blocker.join("config.toml"),
            &store,
            webdav_input("nas", "W:")
        )
        .is_err()
    );
    assert!(store.items.borrow().is_empty());

    // 두 번째 비밀 값 저장이 실패하면 첫 번째도 지우고 설정은 그대로입니다.
    let cfg_path = dir.path().join("config.toml");
    let store = MemStore {
        fail_on: Some("ExpanDrv/nas/proxy_password"),
        ..Default::default()
    };
    assert!(add_drive(&cfg_path, &store, webdav_input("nas", "W:")).is_err());
    assert!(store.items.borrow().is_empty());
    assert!(!cfg_path.exists());
}

fn patch(proxy: serde_json::Value) -> DrivePatch {
    json(serde_json::json!({
        "label": "NAS 2", "mountPoint": "v:", "readOnly": true, "autoMount": false,
        "cache": { "metadataTtlSecs": 10, "blockSizeMib": 8, "memoryLimitMib": 128, "pollIntervalSecs": 0, "diskLimitMib": 256 },
        "transfer": { "uploadKibPerSec": 512, "downloadKibPerSec": 0 },
        "proxy": proxy
    }))
}

#[test]
fn update_keeps_or_drops_proxy_password() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let store = MemStore::default();
    add_drive(&cfg_path, &store, webdav_input("nas", "W:")).unwrap();

    // 암호를 비우면 기존 참조를 유지합니다.
    let keep = serde_json::json!({ "url": "http://proxy.example.com:3128", "username": "pu", "password": "" });
    update_drive(&cfg_path, &store, "nas", patch(keep)).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let d = cfg.drive("nas").unwrap();
    assert_eq!((d.label.as_str(), d.mount_point.as_str()), ("NAS 2", "V:"));
    assert!(d.read_only && !d.auto_mount);
    assert_eq!((d.cache.block_size_mib, d.cache.disk_limit_mib), (8, 256));
    assert_eq!(d.transfer.upload_kib_per_sec, 512);
    assert!(d.proxy.as_ref().unwrap().password.is_some());
    assert!(
        store
            .items
            .borrow()
            .contains_key("ExpanDrv/nas/proxy_password")
    );

    // 프록시를 지우면 저장한 프록시 암호도 지웁니다.
    update_drive(&cfg_path, &store, "nas", patch(serde_json::Value::Null)).unwrap();
    assert!(Config::load(&cfg_path).unwrap().drives[0].proxy.is_none());
    assert!(
        !store
            .items
            .borrow()
            .contains_key("ExpanDrv/nas/proxy_password")
    );

    // 범위를 벗어난 값은 거부합니다.
    let mut bad = patch(serde_json::Value::Null);
    bad.cache.block_size_mib = 0;
    assert!(update_drive(&cfg_path, &store, "nas", bad).is_err());
    assert!(update_drive(&cfg_path, &store, "none", patch(serde_json::Value::Null)).is_err());
}

#[test]
fn set_secret_switches_env_reference_to_credential() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        r#"version = 1
[[drive]]
id = "ftp1"
label = "FTP"
mount_point = "F:"
[drive.backend]
type = "ftp"
host = "ftp.example.com"
username = "me"
password = { from = "env", var = "FTP_PASSWORD" }
"#,
    )
    .unwrap();
    let store = MemStore::default();
    let secret = || Secret(SecretString::from(PW));
    assert!(set_drive_secret(&cfg_path, &store, "ftp1", "key_passphrase", secret()).is_err());
    assert!(
        set_drive_secret(
            &cfg_path,
            &store,
            "ftp1",
            "password",
            Secret(SecretString::from(""))
        )
        .is_err()
    );
    set_drive_secret(&cfg_path, &store, "ftp1", "password", secret()).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let BackendConfig::Ftp(f) = &cfg.drives[0].backend else {
        panic!()
    };
    assert_eq!(
        f.password,
        Some(SecretSource::Credential {
            target: "ExpanDrv/ftp1/password".into()
        })
    );
    assert!(!std::fs::read_to_string(&cfg_path).unwrap().contains(PW));
    assert_eq!(store.items.borrow()["ExpanDrv/ftp1/password"], PW);
}

#[test]
fn delete_removes_drive_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let store = MemStore::default();
    add_drive(&cfg_path, &store, webdav_input("nas", "W:")).unwrap();
    store
        .set("ExpanDrv/other/password", &SecretString::from("x"))
        .unwrap();
    assert_eq!(delete_drive(&cfg_path, &store, "nas").unwrap(), 2);
    assert!(Config::load(&cfg_path).unwrap().drives.is_empty());
    assert_eq!(
        store.list("ExpanDrv/").unwrap(),
        ["ExpanDrv/other/password"]
    );
    assert!(delete_drive(&cfg_path, &store, "nas").is_err());
}

#[test]
fn typed_secrets_resolve_only_entered_values() {
    let mut pending = Vec::new();
    let backend = build_backend(
        "connection-test",
        json(serde_json::json!({
            "type": "ftp", "host": "ftp.example.com", "port": 21, "username": "me",
            "password": PW, "tls": "explicit", "encoding": "utf-8", "root": ""
        })),
        &mut pending,
    )
    .unwrap();
    let BackendConfig::Ftp(f) = backend else {
        panic!()
    };
    assert_eq!(f.root, "/");
    let typed = TypedSecrets::new(pending);
    let got = typed.resolve(f.password.as_ref().unwrap()).unwrap();
    assert_eq!(got.expose_secret(), PW);
    assert!(
        typed
            .resolve(&SecretSource::Env { var: "PATH".into() })
            .is_err()
    );
}

#[test]
fn google_drive_uses_the_builtin_client_when_the_id_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let store = MemStore::default();
    // 보안 비밀만 있으면 어느 클라이언트인지 알 수 없습니다.
    assert!(
        add_drive(
            &cfg_path,
            &store,
            google_input("", Some(login("", "1//rt")))
        )
        .is_err()
    );
    let mut d = google_input("", Some(login("", "1//rt")));
    if let BackendInput::Gdrive { client_secret, .. } = &mut d.backend {
        *client_secret = None;
    }
    add_drive(&cfg_path, &store, d).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let d = cfg.drive("gd").unwrap();
    let detail = drive_detail(d, &store.list("ExpanDrv/gd/").unwrap());
    assert_eq!(detail.secrets.len(), 1, "갱신 토큰만 보입니다");
    set_google_login(&cfg_path, &store, "gd", login("", "1//new")).unwrap();
    assert!(set_google_login(&cfg_path, &store, "gd", login("cid", "1//x")).is_err());
}

fn google_input(client_id: &str, login: Option<GoogleLogin>) -> NewDrive {
    let mut d: NewDrive = json(serde_json::json!({
        "id": "gd", "label": "Google", "mountPoint": "g:", "readOnly": false, "autoMount": true,
        "proxy": null,
        "backend": {
            "type": "gdrive", "clientId": client_id, "clientSecret": "cs-value",
            "session": "google-0", "sharedDriveId": " 0AbC ", "rootFolderId": ""
        }
    }));
    if let BackendInput::Gdrive { login: slot, .. } = &mut d.backend {
        *slot = login;
    }
    d
}

fn login(client_id: &str, token: &str) -> GoogleLogin {
    GoogleLogin {
        client_id: client_id.into(),
        refresh_token: SecretString::from(token),
        account: Some("me@example.com".into()),
    }
}

#[test]
fn google_drive_needs_a_login_and_stores_tokens_as_references() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let store = MemStore::default();
    // 화면 입력만으로는 로그인 결과를 만들 수 없습니다.
    assert!(add_drive(&cfg_path, &store, google_input("cid", None)).is_err());
    let bad: std::result::Result<NewDrive, _> = serde_json::from_value(serde_json::json!({
        "id": "gd", "label": "G", "mountPoint": "G:", "readOnly": false, "autoMount": false, "proxy": null,
        "backend": { "type": "gdrive", "clientId": "c", "session": "s", "login": {"refreshToken": "x"} }
    }));
    assert!(bad.is_err(), "login 필드는 화면에서 받지 않습니다");
    assert!(
        add_drive(
            &cfg_path,
            &store,
            google_input("other", Some(login("cid", "1//rt")))
        )
        .is_err()
    );
    assert!(store.items.borrow().is_empty());

    add_drive(
        &cfg_path,
        &store,
        google_input("cid", Some(login("cid", "1//rt"))),
    )
    .unwrap();
    let text = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        !text.contains("1//rt") && !text.contains("cs-value"),
        "{text}"
    );
    let cfg = Config::load(&cfg_path).unwrap();
    let d = cfg.drive("gd").unwrap();
    let BackendConfig::GoogleDrive(g) = &d.backend else {
        panic!()
    };
    assert_eq!(g.shared_drive_id.as_deref(), Some("0AbC"));
    assert_eq!(g.root_folder_id, None);
    assert_eq!(g.account.as_deref(), Some("me@example.com"));
    assert_eq!(store.items.borrow()["ExpanDrv/gd/refresh_token"], "1//rt");
    assert_eq!(
        store.items.borrow()["ExpanDrv/gd/client_secret"],
        "cs-value"
    );

    let detail = drive_detail(d, &store.list("ExpanDrv/gd/").unwrap());
    assert_eq!(detail.backend, "gdrive");
    assert!(detail.secrets.iter().all(|s| s.stored));
    assert!(!serde_json::to_string(&detail).unwrap().contains("1//rt"));

    // 공개 연결 필드는 공유 드라이브와 루트 폴더만 고칩니다.
    let mut fields = connection::connection_fields(&d.backend);
    assert_eq!(
        fields.keys().collect::<Vec<_>>(),
        ["rootFolderId", "sharedDriveId"]
    );
    fields.insert("sharedDriveId".into(), String::new());
    fields.insert("rootFolderId".into(), "1FoLdEr_x".into());
    let BackendConfig::GoogleDrive(edited) =
        connection::edited_backend(&d.backend, &fields).unwrap()
    else {
        panic!()
    };
    assert_eq!(edited.shared_drive_id, None);
    assert_eq!(edited.root_folder_id.as_deref(), Some("1FoLdEr_x"));
    assert_eq!(edited.refresh_token, g.refresh_token);
    fields.insert("rootFolderId".into(), "../x".into());
    assert!(connection::edited_backend(&d.backend, &fields).is_err());

    // 다시 로그인하면 같은 대상에 새 토큰을 저장합니다.
    assert!(set_google_login(&cfg_path, &store, "gd", login("other", "1//x")).is_err());
    set_google_login(&cfg_path, &store, "gd", login("cid", "1//new")).unwrap();
    assert_eq!(store.items.borrow()["ExpanDrv/gd/refresh_token"], "1//new");
    set_drive_secret(
        &cfg_path,
        &store,
        "gd",
        "client_secret",
        Secret(SecretString::from("cs2")),
    )
    .unwrap();
    assert_eq!(store.items.borrow()["ExpanDrv/gd/client_secret"], "cs2");
    assert!(
        set_drive_secret(
            &cfg_path,
            &store,
            "gd",
            "password",
            Secret(SecretString::from("x"))
        )
        .is_err()
    );
}
