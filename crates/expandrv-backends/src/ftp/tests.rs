use super::wire::{self, Charset, Fail, PASS_PLACEHOLDER};
use super::*;
use expandrv_core::ftps::{
    FtpCertificateError, FtpCertificateIssue as Issue, FtpTlsStage, FtpTrustedCertificate,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use sha2::{Digest, Sha256};
use suppaftp::Encoding as _;
use suppaftp::tokio_rustls::TlsAcceptor;
use suppaftp::tokio_rustls::server::TlsStream;
use suppaftp::types::Response;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

struct NoSecrets;

impl SecretResolver for NoSecrets {
    fn resolve(&self, _: &expandrv_core::config::SecretSource) -> Result<SecretString> {
        panic!("테스트 연결에는 저장된 암호가 없습니다")
    }
}

fn server_certificate(expired: bool) -> (CertificateDer<'static>, Vec<u8>) {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
    params.not_before = rcgen::date_time_ymd(2010, 1, 1);
    params.not_after = rcgen::date_time_ymd(if expired { 2020 } else { 2090 }, 1, 1);
    let key = rcgen::KeyPair::generate().unwrap();
    (
        params.self_signed(&key).unwrap().der().clone(),
        key.serialize_der(),
    )
}

fn tls_server(cert: CertificateDer<'static>, key: &[u8]) -> Arc<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    // 테스트는 인증서와 서명 키를 독립적으로 주어 서명 오류도 검증합니다.
    let key = provider
        .key_provider
        .load_private_key(PrivatePkcs8KeyDer::from(key.to_vec()).into())
        .unwrap();
    let certified = CertifiedKey::new(vec![cert], key);
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(certified))),
    )
}

async fn accept_control(
    listener: &TcpListener,
    mode: FtpTls,
    tls: Arc<rustls::ServerConfig>,
) -> Option<BufReader<TlsStream<TcpStream>>> {
    let (mut socket, _) = listener.accept().await.unwrap();
    if mode == FtpTls::Explicit {
        socket.write_all(b"220 Local FTPS test\r\n").await.unwrap();
        let mut plain = BufReader::new(socket);
        let mut line = String::new();
        plain.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim_end(), "AUTH TLS");
        socket = plain.into_inner();
        socket.write_all(b"234 Proceed\r\n").await.unwrap();
    }
    let mut tls = TlsAcceptor::from(tls).accept(socket).await.ok()?;
    assert!(tls.get_ref().1.alpn_protocol().is_none());
    if mode == FtpTls::Implicit {
        tls.write_all(b"220 Local FTPS test\r\n").await.ok()?;
    }
    Some(BufReader::new(tls))
}

async fn ftps_attempt(
    listener: &TcpListener,
    cfg: &FtpConfig,
    cert: CertificateDer<'static>,
    key: &[u8],
) -> (Result<()>, Vec<String>) {
    let serve = async {
        let Some(mut tls) = accept_control(listener, cfg.tls, tls_server(cert, key)).await else {
            return Vec::new();
        };
        let mut commands = Vec::new();
        loop {
            let mut line = String::new();
            match tls.read_line(&mut line).await {
                Ok(n) if n > 0 => {}
                _ => break,
            }
            let command = line.split_whitespace().next().unwrap();
            commands.push(command.to_owned());
            let reply: &[u8] = match command {
                "USER" => b"331 Continue\r\n",
                "PASS" => b"230 Signed in\r\n",
                "FEAT" => b"502 Unsupported\r\n",
                _ => b"200 OK\r\n",
            };
            if tls.get_mut().write_all(reply).await.is_err() || command == "TYPE" {
                break;
            }
        }
        commands
    };
    let client = async { FtpBackend::connect(cfg, &NoSecrets).await.map(drop) };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap()
}

fn certificate_failure(result: Result<()>, commands: &[String]) -> Box<FtpCertificateError> {
    assert!(
        !commands
            .iter()
            .any(|command| command == "USER" || command == "PASS"),
        "{commands:?}"
    );
    match result {
        Err(Error::FtpCertificate(details)) => details,
        other => panic!("expected a structured FTPS certificate error: {other:?}"),
    }
}

#[tokio::test]
async fn approved_ftps_data_channel_supports_resumption_and_checks_full_handshakes() {
    let (cert, key) = server_certificate(false);
    let (different, different_key) = server_certificate(false);
    let pinned = format!("{:X}", Sha256::digest(cert.as_ref()));
    for expected in [
        Some(rustls::HandshakeKind::Resumed),
        Some(rustls::HandshakeKind::Full),
        None,
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = data.local_addr().unwrap().port();
        let mut cfg = toml_config_for_tls_test();
        cfg.host = "127.0.0.1".into();
        cfg.port = listener.local_addr().unwrap().port();
        cfg.trusted_cert = Some(FtpTrustedCertificate {
            sha256: pinned.clone(),
            endpoint: cfg.endpoint(),
        });
        let control_tls = tls_server(cert.clone(), &key);
        let data_tls = match expected {
            Some(rustls::HandshakeKind::Resumed) => control_tls.clone(),
            Some(_) => tls_server(cert.clone(), &key),
            None => tls_server(different.clone(), &different_key),
        };
        let serve = async {
            let mut control = accept_control(&listener, cfg.tls, control_tls)
                .await
                .unwrap();
            loop {
                let mut line = String::new();
                assert!(control.read_line(&mut line).await.unwrap() > 0);
                let command = line.split_whitespace().next().unwrap();
                let reply = match command {
                    "USER" => "331 Continue\r\n".into(),
                    "PASS" => "230 Signed in\r\n".into(),
                    "FEAT" => "502 Unsupported\r\n".into(),
                    "CWD" => "250 Directory changed\r\n".into(),
                    "PASV" => format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        port / 256,
                        port % 256
                    ),
                    "LIST" => "150 Starting data transfer\r\n".into(),
                    _ => "200 OK\r\n".into(),
                };
                control.get_mut().write_all(reply.as_bytes()).await.unwrap();
                if command == "LIST" {
                    break;
                }
            }
            let (stream, _) = data.accept().await.unwrap();
            let Ok(mut tls) = TlsAcceptor::from(data_tls).accept(stream).await else {
                return None;
            };
            let handshake = tls.get_ref().1.handshake_kind();
            tls.write_all(b"-rw-r--r-- 1 test test 1 Jan 01 2025 payload.txt\r\n")
                .await
                .unwrap();
            tls.shutdown().await.unwrap();
            control
                .get_mut()
                .write_all(b"226 Transfer complete\r\n")
                .await
                .unwrap();
            handshake
        };
        let client = async {
            FtpBackend::connect(&cfg, &NoSecrets)
                .await?
                .list(&RemotePath::root())
                .await
        };
        let (result, handshake) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
        if expected.is_some() {
            assert_eq!(handshake, expected);
            assert_eq!(result.unwrap()[0].name, "payload.txt");
        } else {
            let Err(Error::FtpCertificate(error)) = result else {
                panic!("expected data certificate error: {result:?}")
            };
            assert_eq!(error.stage, FtpTlsStage::Data);
            assert!(error.issues.contains(&Issue::Changed));
            assert!(!error.can_approve());
            assert_eq!(error.previous_sha256.as_deref(), Some(pinned.as_str()));
            assert_eq!(
                error.certificate.unwrap().sha256,
                format!("{:X}", Sha256::digest(different.as_ref()))
            );
        }
    }
}

#[tokio::test]
async fn ftps_approval_requires_the_same_certificate_and_endpoint() {
    let (cert, key) = server_certificate(false);
    let (replacement, replacement_key) = server_certificate(false);
    for mode in [FtpTls::Explicit, FtpTls::Implicit] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = toml_config_for_tls_test();
        cfg.host = "127.0.0.1".into();
        cfg.port = listener.local_addr().unwrap().port();
        cfg.tls = mode;
        let (result, commands) = ftps_attempt(&listener, &cfg, cert.clone(), &key).await;
        let failure = certificate_failure(result, &commands);
        assert_eq!(failure.stage, FtpTlsStage::Control);
        assert!(failure.can_approve(), "{failure:?}");
        assert!(
            failure.issues.contains(&Issue::UnknownIssuer),
            "{failure:?}"
        );
        assert!(failure.issues.contains(&Issue::NameMismatch), "{failure:?}");
        let details = failure.certificate.unwrap();
        assert_eq!(
            details.sha256,
            format!("{:X}", Sha256::digest(cert.as_ref()))
        );
        assert!(details.san.contains(&"localhost".to_owned()));
        assert!(!details.subject.is_empty() && !details.issuer.is_empty());
        cfg.trusted_cert = Some(FtpTrustedCertificate {
            sha256: details.sha256.clone(),
            endpoint: cfg.endpoint(),
        });

        let (result, commands) = ftps_attempt(&listener, &cfg, cert.clone(), &key).await;
        result.unwrap();
        assert!(commands.windows(2).any(|pair| pair == ["USER", "PASS"]));

        cfg.host = "localhost".into();
        assert!(cfg.active_trusted_cert().is_none());
        let (result, commands) = ftps_attempt(&listener, &cfg, cert.clone(), &key).await;
        let moved = certificate_failure(result, &commands);
        assert!(moved.previous_sha256.is_none());
        cfg.host = "127.0.0.1".into();

        let (result, commands) =
            ftps_attempt(&listener, &cfg, replacement.clone(), &replacement_key).await;
        let changed = certificate_failure(result, &commands);
        assert!(changed.issues.contains(&Issue::Changed));
        assert_eq!(
            changed.previous_sha256.as_deref(),
            Some(details.sha256.as_str())
        );
        let replacement_details = changed.certificate.unwrap();
        assert_eq!(
            replacement_details.sha256,
            format!("{:X}", Sha256::digest(replacement.as_ref()))
        );
        cfg.trusted_cert = Some(FtpTrustedCertificate {
            sha256: replacement_details.sha256,
            endpoint: cfg.endpoint(),
        });
        let (result, _) =
            ftps_attempt(&listener, &cfg, replacement.clone(), &replacement_key).await;
        result.unwrap();

        cfg.trusted_cert = None;
        cfg.pinned_cert_sha256 = Some(details.sha256);
        let (result, _) = ftps_attempt(&listener, &cfg, cert.clone(), &key).await;
        result.unwrap();
        let (result, commands) =
            ftps_attempt(&listener, &cfg, replacement.clone(), &replacement_key).await;
        assert!(
            certificate_failure(result, &commands)
                .issues
                .contains(&Issue::Changed)
        );
    }
}

#[tokio::test]
async fn ftps_reports_expiry_and_name_and_rejects_bad_certificates() {
    let (expired, key) = server_certificate(true);
    let (_, other_key) = server_certificate(false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = toml_config_for_tls_test();
    cfg.host = "127.0.0.1".into();
    cfg.port = listener.local_addr().unwrap().port();
    let (result, commands) = ftps_attempt(&listener, &cfg, expired.clone(), &key).await;
    let failure = certificate_failure(result, &commands);
    assert!(failure.can_approve(), "{failure:?}");
    for issue in [Issue::Expired, Issue::NameMismatch, Issue::UnknownIssuer] {
        assert!(failure.issues.contains(&issue), "{failure:?}");
    }
    assert!(failure.certificate.unwrap().not_after.starts_with("2020"));

    let (result, commands) = ftps_attempt(&listener, &cfg, expired, &other_key).await;
    let failure = certificate_failure(result, &commands);
    assert!(!failure.can_approve());
    assert!(failure.issues.contains(&Issue::BadSignature), "{failure:?}");

    let (result, commands) = ftps_attempt(
        &listener,
        &cfg,
        CertificateDer::from(vec![0x30, 0x00]),
        &key,
    )
    .await;
    let failure = certificate_failure(result, &commands);
    assert_eq!(failure.issues, [Issue::Malformed]);
    assert!(!failure.can_approve());
}

fn toml_config_for_tls_test() -> FtpConfig {
    FtpConfig {
        host: "localhost".into(),
        port: 21,
        username: "anonymous".into(),
        password: None,
        tls: FtpTls::Explicit,
        pinned_cert_sha256: None,
        trusted_cert: None,
        encoding: "utf-8".into(),
        root: "/".into(),
    }
}

#[test]
fn ftps_rejects_invalid_pin_and_plaintext_pin() {
    let mut cfg = toml_config_for_tls_test();
    cfg.pinned_cert_sha256 = Some("invalid".into());
    assert!(Policy::new(&cfg).is_err());
    cfg.pinned_cert_sha256 = Some("00".repeat(32));
    cfg.tls = FtpTls::None;
    assert!(Policy::new(&cfg).is_err());
}

#[test]
fn euc_kr_names_roundtrip() {
    let cs = Charset::new("euc-kr").unwrap();
    // "한글 파일.txt"의 EUC-KR 바이트
    let raw = b"\xc7\xd1\xb1\xdb \xc6\xc4\xc0\xcf.txt";
    assert_eq!(cs.decode(raw), "한글 파일.txt");
    assert_eq!(
        cs.encode("RETR /한글 파일.txt\r\n").unwrap(),
        [b"RETR /".as_slice(), raw, b"\r\n"].concat()
    );
    // EUC-KR로 표현할 수 없는 문자는 보내지 않습니다.
    assert!(cs.encode("RETR /😀\r\n").is_err());
    assert!(!cs.is_utf8());

    let utf8 = Charset::new("UTF-8").unwrap();
    assert!(utf8.is_utf8());
    assert_eq!(utf8.decode("한글".as_bytes()), "한글");
    assert!(Charset::new("utf-16le").is_err());
    assert!(Charset::new("no-such-charset").is_err());
}

#[test]
fn password_only_substituted_on_wire() {
    let cs = Charset::new("utf-8")
        .unwrap()
        .with_password(SecretString::from("s3cr\u{e9}t"));
    let line = cs.encode(&format!("PASS {PASS_PLACEHOLDER}\r\n")).unwrap();
    assert_eq!(line, "PASS s3cr\u{e9}t\r\n".as_bytes());
    // 다른 명령에는 자리표시자를 그대로 둡니다.
    assert_eq!(
        cs.encode(&format!("USER {PASS_PLACEHOLDER}\r\n")).unwrap(),
        format!("USER {PASS_PLACEHOLDER}\r\n").as_bytes()
    );
    assert!(!format!("{cs:?}").contains("s3cr"));
}

fn reply(text: &str) -> Fail {
    let code: u32 = text[..3].parse().unwrap();
    Fail::Ftp(FtpError::UnexpectedResponse(Response::new(
        Status::from(code),
        format!("{text}\r\n").into_bytes(),
    )))
}

#[test]
fn reply_codes_map_to_errors() {
    let map = |t: &str| reply(t).into_error();
    assert!(matches!(
        map("550 No such file or directory."),
        Error::NotFound
    ));
    assert!(matches!(
        map("550 Permission denied."),
        Error::PermissionDenied
    ));
    assert!(matches!(
        map("550 Directory not empty"),
        Error::DirectoryNotEmpty
    ));
    assert!(matches!(map("530 Login incorrect."), Error::Auth(_)));
    assert!(matches!(map("552 Quota exceeded"), Error::StorageFull));
    assert!(matches!(
        map("553 Could not create file."),
        Error::InvalidPath(_)
    ));
    assert!(matches!(map("421 Timeout."), Error::Network(_)));
    assert!(matches!(
        map("554 Invalid REST parameter."),
        Error::Protocol(_)
    ));

    // 응답 코드 오류는 연결을 계속 쓰고, 421과 I/O 오류는 연결을 버립니다.
    assert!(!reply("550 x").is_broken());
    assert_eq!(reply("554 x").code(), Some(554));
    assert!(reply("421 bye").is_broken() && reply("421 bye").is_retryable());
    let io = Fail::Ftp(FtpError::ConnectionError(std::io::Error::from(
        std::io::ErrorKind::ConnectionReset,
    )));
    assert!(io.is_broken() && io.is_retryable());
    assert!(matches!(io.into_error(), Error::Network(_)));
    let timeout = Fail::Ftp(FtpError::ConnectionError(std::io::Error::from(
        std::io::ErrorKind::TimedOut,
    )));
    assert!(matches!(timeout.into_error(), Error::Timeout));
    assert!(Fail::Timeout.is_broken() && !Fail::Timeout.is_retryable());
    assert!(matches!(wire::reply_error(0, "?"), Error::Protocol(_)));
}

#[test]
fn remote_path_helpers() {
    assert_eq!(split_remote("/a/b c"), Some(("/a".to_owned(), "b c")));
    assert_eq!(split_remote("/a"), Some(("/".to_owned(), "a")));
    assert_eq!(split_remote("/"), None);
}

#[test]
fn feats_from_feat_reply() {
    let mut map = suppaftp::types::Features::new();
    for k in ["MLST", "mfmt", "UTF8", "SIZE", "EPSV"] {
        map.insert(k.to_owned(), None);
    }
    let f = Feats::from_map(&map);
    assert!(f.mlst && f.mfmt && f.utf8 && f.size && f.epsv && !f.mdtm);
    assert_eq!(
        Feats::from_map(&suppaftp::types::Features::new()),
        Feats::default()
    );
}

#[tokio::test(start_paused = true)]
async fn read_until_stall_reports_end_more_data_and_stall() {
    use tokio::io::AsyncWriteExt;
    let (mut tx, mut rx) = tokio::io::duplex(64);
    tx.write_all(b"0123456789").await.unwrap();
    drop(tx);
    let mut buf = Vec::new();
    assert_eq!(
        read_until_stall(&mut rx, 20, &mut buf).await.unwrap(),
        Tail::Eof
    );
    assert_eq!(buf, b"0123456789");

    let (mut tx, mut rx) = tokio::io::duplex(64);
    tx.write_all(b"0123456789").await.unwrap();
    let mut buf = Vec::new();
    assert_eq!(
        read_until_stall(&mut rx, 4, &mut buf).await.unwrap(),
        Tail::More(Some(b'4'))
    );
    assert_eq!(buf, b"0123");

    // 서버가 연결을 연 채 데이터를 보내지 않으면 제한 시간 뒤 멈춤으로 알립니다.
    let (mut tx, mut rx) = tokio::io::duplex(64);
    tx.write_all(b"abc").await.unwrap();
    let mut buf = Vec::new();
    let started = tokio::time::Instant::now();
    assert_eq!(
        read_until_stall(&mut rx, 10, &mut buf).await.unwrap(),
        Tail::Stalled
    );
    assert_eq!(started.elapsed(), STALL_TIMEOUT);
    assert_eq!(buf, b"abc");
    drop(tx);
}
