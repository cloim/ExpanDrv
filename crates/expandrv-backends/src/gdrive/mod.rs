//! Google Drive 백엔드(Drive API v3). 경로를 파일 ID로 해석해 REST로 접근합니다.
//!
//! - 경로 해석: 부모 폴더 ID 아래에서 이름으로 찾고 폴더 ID는 메모리에 보관합니다. 같은 이름이
//!   여러 개면 가장 최근에 수정한 항목 하나만 보입니다(목록과 조회가 같은 기준을 씁니다).
//! - Google 문서, 스프레드시트 같은 Workspace 파일과 바로가기는 내려받을 내용이 없어 목록에서 뺍니다.
//! - 삭제는 Drive 휴지통으로 옮깁니다. 네트워크 드라이브는 탐색기 휴지통을 거치지 않으므로
//!   실수로 지운 파일을 Drive 웹에서 되살릴 수 있습니다.
//! - 업로드는 재개 가능 업로드 세션을 씁니다. 스트리밍 업로드는 8MiB 단위로 보내고 마지막에 확정합니다.

pub mod oauth;
#[cfg(test)]
mod tests;

use crate::proxy::Proxy;
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use expandrv_core::config::{GoogleDriveConfig, SecretResolver};
use expandrv_core::{
    Backend, Capabilities, Entry, EntryKind, Error, Quota, RemotePath, Result, UploadHint,
    UploadSession, WriteSource,
};
use oauth::OAuthClient;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, LOCATION, RANGE};
use reqwest::{Body, RequestBuilder, Response, StatusCode, Url};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;

const MIB: usize = 1 << 20;
const API_BASE: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime,createdTime,md5Checksum,version,trashed,parents,\
     capabilities(canEdit)";
/// 이 크기 이하는 메타데이터와 내용을 한 요청(multipart)으로 올립니다.
const MULTIPART_MAX: usize = 5 * MIB;
/// 재개 가능 업로드 조각 크기. 256KiB의 배수여야 합니다.
const CHUNK: usize = 8 * MIB;
const PAGE_SIZE: &str = "1000";
const MAX_RETRIES: u32 = 4;
/// 동시에 보낼 요청 수. 백그라운드 업로드가 8개를 쓰면 작은 파일을 초당 두세 개 올리며, 더 늘리면 Drive의
/// 계정별 쓰기 한도에 가까워집니다.
const PARALLEL_REQUESTS: usize = 10;
/// 만료 직전 토큰을 쓰지 않도록 미리 갱신합니다.
const TOKEN_MARGIN: Duration = Duration::from_secs(60);
/// 방금 확인한 파일 ID로 바로 올릴 수 있는 시간. 프로그램이 파일을 열어 저장하는 동안의 재조회를 줄입니다.
const RECENT_TTL: Duration = Duration::from_secs(3);
/// 목록이나 조회로 알아낸 파일 ID로 내용을 바로 읽는 시간. VFS의 기본 메타데이터 유효 시간과 같습니다.
const KNOWN_TTL: Duration = Duration::from_secs(30);

/// API 주소. 테스트에서 로컬 서버로 바꿉니다.
#[derive(Debug, Clone)]
pub(crate) struct Endpoints {
    pub api: String,
    pub upload: String,
    pub token: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            api: API_BASE.into(),
            upload: UPLOAD_BASE.into(),
            token: oauth::TOKEN_URL.into(),
        }
    }
}

#[derive(Clone)]
pub struct GoogleDriveBackend {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    ep: Endpoints,
    client: OAuthClient,
    refresh_token: SecretString,
    token: tokio::sync::Mutex<Option<(SecretString, Instant)>>,
    shared_drive: Option<String>,
    root_id: String,
    /// 폴더 경로 → 폴더 ID. 루트는 넣지 않습니다.
    dirs: Mutex<HashMap<RemotePath, String>>,
    /// 방금 확인한 파일과 그 부모 폴더 ID
    recent: Mutex<HashMap<RemotePath, (DriveFile, String, Instant)>>,
    /// 목록이나 조회로 알아낸 파일 ID와 그 시각. 읽기에만 씁니다.
    known: Mutex<HashMap<RemotePath, (String, Instant)>>,
    /// 확정하는 중인 새 파일의 부모 폴더 ID와 이름. 끝나면 만든 파일을 남기고 닫힙니다.
    creating: Mutex<HashMap<(String, String), Creating>>,
}

type Creating = watch::Receiver<Option<DriveFile>>;

/// Drive 파일 리소스에서 쓰는 필드
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriveFile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub mime_type: String,
    /// int64를 문자열로 보냅니다. 폴더와 Workspace 파일에는 없습니다.
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub modified_time: Option<String>,
    #[serde(default)]
    pub created_time: Option<String>,
    #[serde(default)]
    pub md5_checksum: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    trashed: Option<bool>,
    #[serde(default)]
    parents: Option<Vec<String>>,
    #[serde(default)]
    pub capabilities: Option<FileCapabilities>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileCapabilities {
    #[serde(default)]
    pub can_edit: Option<bool>,
}

impl DriveFile {
    fn is_folder(&self) -> bool {
        self.mime_type == FOLDER_MIME
    }

    /// 파일 시스템에 보일 항목. Workspace 파일, 바로가기, Windows에서 쓸 수 없는 이름은 `None`입니다.
    pub(crate) fn entry(&self) -> Option<Entry> {
        if !self.is_folder() && self.mime_type.starts_with("application/vnd.google-apps.") {
            return None;
        }
        if self.name.contains(['/', '\\']) || RemotePath::root().join(&self.name).is_err() {
            return None;
        }
        let mut e = if self.is_folder() {
            Entry::dir(self.name.clone())
        } else {
            Entry::file(
                self.name.clone(),
                self.size
                    .as_deref()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
            )
        };
        e.modified = self.modified_time.as_deref().and_then(parse_time);
        e.created = self.created_time.as_deref().and_then(parse_time);
        if !self.is_folder() {
            e.etag = self
                .md5_checksum
                .clone()
                .or_else(|| self.version.as_ref().map(|v| format!("v{v}")));
        }
        e.readonly = self
            .capabilities
            .as_ref()
            .and_then(|c| c.can_edit)
            .is_some_and(|edit| !edit);
        Some(e)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    #[serde(default)]
    next_page_token: Option<String>,
    #[serde(default)]
    files: Vec<DriveFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct About {
    #[serde(default)]
    user: Option<AboutUser>,
    #[serde(default)]
    storage_quota: Option<StorageQuota>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AboutUser {
    #[serde(default)]
    email_address: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StorageQuota {
    #[serde(default)]
    limit: Option<String>,
    #[serde(default)]
    usage: Option<String>,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: ApiError,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    errors: Vec<ApiErrorItem>,
}

#[derive(Deserialize)]
struct ApiErrorItem {
    #[serde(default)]
    reason: String,
}

fn parse_time(s: &str) -> Option<SystemTime> {
    s.trim()
        .parse::<jiff::Timestamp>()
        .ok()
        .map(SystemTime::from)
}

fn format_time(t: SystemTime) -> Result<String> {
    let ts = jiff::Timestamp::try_from(t)
        .map_err(|e| Error::InvalidPath(format!("수정 시각을 표현할 수 없습니다: {e}")))?;
    Ok(ts.round(jiff::Unit::Millisecond).unwrap_or(ts).to_string())
}

/// Drive 검색 문자열 안의 따옴표 값
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Drive ID에는 영문, 숫자, `-`, `_`만 씁니다. URL 경로에 넣기 전에 확인합니다.
pub(crate) fn check_id(what: &str, id: &str) -> Result<String> {
    let id = id.trim();
    if id.is_empty()
        || id.len() > 256
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(Error::Config(format!("{what} {id:?}가 올바르지 않습니다")));
    }
    Ok(id.to_owned())
}

pub(crate) fn net_err(e: reqwest::Error) -> Error {
    // 업로드 세션 주소가 오류 문자열에 남지 않도록 지웁니다.
    let e = e.without_url();
    if e.is_timeout() {
        return Error::Timeout;
    }
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    Error::Network(msg)
}

/// 재시도할 만한 응답인지와 사용자에게 보일 오류
pub(crate) fn api_error(status: u16, body: &str) -> (bool, Error) {
    let parsed = serde_json::from_str::<ApiErrorBody>(body).ok();
    let message = parsed
        .as_ref()
        .map(|b| b.error.message.clone())
        .unwrap_or_default();
    let reasons: Vec<&str> = parsed
        .as_ref()
        .map(|b| b.error.errors.iter().map(|e| e.reason.as_str()).collect())
        .unwrap_or_default();
    let has = |r: &str| reasons.contains(&r);
    let detail = |what: &str| {
        if message.is_empty() {
            what.to_owned()
        } else {
            format!("{what}: {message}")
        }
    };
    match status {
        401 => (false, Error::Auth(detail("Google 인증이 거부되었습니다"))),
        403 if has("rateLimitExceeded") || has("userRateLimitExceeded") => (
            true,
            Error::Network(detail("Google Drive 요청 한도를 넘었습니다")),
        ),
        403 if has("storageQuotaExceeded") => (false, Error::StorageFull),
        403 if has("accessNotConfigured") || has("SERVICE_DISABLED") => (
            false,
            Error::Config(detail(
                "Google Cloud 프로젝트에서 Google Drive API를 사용 설정하세요",
            )),
        ),
        403 if has("insufficientPermissions") || has("ACCESS_TOKEN_SCOPE_INSUFFICIENT") => (
            false,
            Error::Auth(detail("Drive 접근 범위가 부족합니다. 다시 로그인하세요")),
        ),
        403 => (false, Error::PermissionDenied),
        404 => (false, Error::NotFound),
        409 => (false, Error::AlreadyExists),
        429 => (
            true,
            Error::Network(detail("Google Drive 요청이 너무 많습니다")),
        ),
        500..=599 => (
            true,
            Error::Network(detail(&format!("Google Drive 서버 오류(HTTP {status})"))),
        ),
        _ => (
            false,
            Error::Protocol(detail(&format!("Google Drive 응답 HTTP {status}"))),
        ),
    }
}

/// Drive API 요청에 공통으로 붙이는 공유 드라이브 지원 표시
fn with_drive_params(mut url: Url, params: &[(&str, &str)]) -> Url {
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("supportsAllDrives", "true");
        for (k, v) in params {
            q.append_pair(k, v);
        }
    }
    url
}

fn json_body(value: &serde_json::Value) -> Bytes {
    Bytes::from(serde_json::to_vec(value).unwrap_or_default())
}

impl GoogleDriveBackend {
    /// 설정으로 백엔드를 만들고 루트 폴더 접근을 확인합니다.
    pub async fn connect(cfg: &GoogleDriveConfig, secrets: &dyn SecretResolver) -> Result<Self> {
        Self::connect_via(cfg, secrets, None).await
    }

    pub async fn connect_via(
        cfg: &GoogleDriveConfig,
        secrets: &dyn SecretResolver,
        proxy: Option<Arc<Proxy>>,
    ) -> Result<Self> {
        let refresh_token = secrets.resolve(&cfg.refresh_token)?;
        let secret = cfg
            .client_secret
            .as_ref()
            .map(|s| secrets.resolve(s))
            .transpose()?;
        let http = http_client(proxy.as_deref())?;
        let be = Self::build(cfg, http, refresh_token, secret, Endpoints::default())?;
        be.verify().await?;
        Ok(be)
    }

    pub(crate) fn build(
        cfg: &GoogleDriveConfig,
        http: reqwest::Client,
        refresh_token: SecretString,
        client_secret: Option<SecretString>,
        ep: Endpoints,
    ) -> Result<Self> {
        let client = oauth::client_for(&cfg.client_id, client_secret)?;
        let shared_drive = cfg
            .shared_drive_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| check_id("공유 드라이브 ID", s))
            .transpose()?;
        let root_folder = cfg
            .root_folder_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| check_id("루트 폴더 ID", s))
            .transpose()?;
        let root_id = root_folder
            .or_else(|| shared_drive.clone())
            .unwrap_or_else(|| "root".to_owned());
        Ok(Self {
            inner: Arc::new(Inner {
                http,
                ep,
                client,
                refresh_token,
                token: tokio::sync::Mutex::new(None),
                shared_drive,
                root_id,
                dirs: Mutex::new(HashMap::new()),
                recent: Mutex::new(HashMap::new()),
                known: Mutex::new(HashMap::new()),
                creating: Mutex::new(HashMap::new()),
            }),
        })
    }

    async fn verify(&self) -> Result<()> {
        let root = self.inner.root_id.clone();
        match self.get_file(&root).await {
            Ok(f) if f.is_folder() => Ok(()),
            Ok(_) => Err(Error::Config("루트 폴더 ID가 폴더가 아닙니다".into())),
            Err(Error::NotFound) => Err(Error::Config(
                "루트 폴더 또는 공유 드라이브를 찾을 수 없습니다. ID와 접근 권한을 확인하세요"
                    .into(),
            )),
            Err(e) => Err(e),
        }
    }

    /// 로그인한 계정의 이메일 주소(표시용)
    pub async fn account_email(&self) -> Result<Option<String>> {
        let url = self.api_url("about", &[("fields", "user(emailAddress)")])?;
        let about: About = self.json(|| self.inner.http.get(url.clone())).await?;
        Ok(about.user.and_then(|u| u.email_address))
    }

    fn api_url(&self, path: &str, params: &[(&str, &str)]) -> Result<Url> {
        let url = Url::parse(&format!("{}/{path}", self.inner.ep.api))
            .map_err(|e| Error::Config(format!("API 주소 오류: {e}")))?;
        Ok(with_drive_params(url, params))
    }

    fn upload_url(&self, path: &str, params: &[(&str, &str)]) -> Result<Url> {
        let url = Url::parse(&format!("{}/{path}", self.inner.ep.upload))
            .map_err(|e| Error::Config(format!("업로드 주소 오류: {e}")))?;
        Ok(with_drive_params(url, params))
    }

    /// 유효한 접근 토큰. 만료가 가까우면 갱신 토큰으로 새로 받습니다.
    async fn access_token(&self) -> Result<SecretString> {
        let mut slot = self.inner.token.lock().await;
        if let Some((t, until)) = slot.as_ref()
            && Instant::now() + TOKEN_MARGIN < *until
        {
            return Ok(t.clone());
        }
        let fresh = oauth::refresh(
            &self.inner.http,
            &self.inner.ep.token,
            &self.inner.client,
            &self.inner.refresh_token,
        )
        .await?;
        *slot = Some((fresh.token.clone(), Instant::now() + fresh.expires_in));
        Ok(fresh.token)
    }

    /// 서버가 거부한 토큰을 버립니다. 그사이 다른 작업이 새로 받은 토큰은 유지합니다.
    async fn drop_token(&self, used: &SecretString) {
        let mut slot = self.inner.token.lock().await;
        if slot
            .as_ref()
            .is_some_and(|(t, _)| t.expose_secret() == used.expose_secret())
        {
            *slot = None;
        }
    }

    /// 요청을 보내고 2xx 또는 `accept` 상태면 응답을 돌려줍니다. 토큰 만료는 한 번 갱신하고,
    /// 요청 한도와 서버 오류는 지수 백오프로 다시 보냅니다. `build`는 매 시도마다 요청을 새로 만듭니다.
    async fn exec(
        &self,
        build: impl Fn() -> RequestBuilder,
        accept: &[StatusCode],
    ) -> Result<Response> {
        let mut refreshed = false;
        let mut attempt = 0u32;
        loop {
            let token = self.access_token().await?;
            let sent = send_logged(build().bearer_auth(token.expose_secret())).await;
            let resp = match sent {
                Ok(r) => r,
                // 연결 전 실패만 다시 보냅니다. 응답 대기 중 시간 초과는 서버가 처리했을 수 있어
                // 생성 요청이 중복되지 않도록 그대로 돌려줍니다.
                Err(e) if attempt < MAX_RETRIES && e.is_connect() => {
                    attempt += 1;
                    backoff(attempt).await;
                    continue;
                }
                Err(e) => return Err(net_err(e)),
            };
            let status = resp.status();
            if status.is_success() || accept.contains(&status) {
                return Ok(resp);
            }
            if status == StatusCode::UNAUTHORIZED && !refreshed {
                self.drop_token(&token).await;
                refreshed = true;
                continue;
            }
            let body = resp.text().await.unwrap_or_default();
            let (retry, err) = api_error(status.as_u16(), &body);
            if retry && attempt < MAX_RETRIES {
                attempt += 1;
                backoff(attempt).await;
                continue;
            }
            return Err(err);
        }
    }

    /// 한 번만 보낼 수 있는 요청(스트림 본문). 토큰은 미리 갱신해 둡니다.
    async fn exec_once(&self, rb: RequestBuilder, accept: &[StatusCode]) -> Result<Response> {
        let token = self.access_token().await?;
        let resp = send_logged(rb.bearer_auth(token.expose_secret()))
            .await
            .map_err(net_err)?;
        let status = resp.status();
        if status.is_success() || accept.contains(&status) {
            return Ok(resp);
        }
        if status == StatusCode::UNAUTHORIZED {
            self.drop_token(&token).await;
        }
        let body = resp.text().await.unwrap_or_default();
        Err(api_error(status.as_u16(), &body).1)
    }

    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        build: impl Fn() -> RequestBuilder,
    ) -> Result<T> {
        let resp = self.exec(build, &[]).await?;
        parse_json(resp).await
    }

    async fn get_file(&self, id: &str) -> Result<DriveFile> {
        let url = self.api_url(&format!("files/{id}"), &[("fields", FILE_FIELDS)])?;
        self.json(|| self.inner.http.get(url.clone())).await
    }

    /// `files.list` 한 쪽. 공유 드라이브면 그 드라이브만 검색합니다.
    async fn list_page(
        &self,
        q: &str,
        page_size: &str,
        page_token: Option<&str>,
    ) -> Result<FileList> {
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let mut params = vec![
            ("q", q),
            ("fields", fields.as_str()),
            ("pageSize", page_size),
            ("orderBy", "modifiedTime desc"),
            ("includeItemsFromAllDrives", "true"),
        ];
        if let Some(d) = &self.inner.shared_drive {
            params.push(("corpora", "drive"));
            params.push(("driveId", d));
        }
        if let Some(t) = page_token {
            params.push(("pageToken", t));
        }
        let url = self.api_url("files", &params)?;
        self.json(|| self.inner.http.get(url.clone())).await
    }

    /// 부모 폴더 아래 `name` 항목. 같은 이름이 여럿이면 보이는 항목 중 가장 최근에 수정한 항목이고,
    /// 보이는 항목이 없으면 숨긴 항목(Workspace 파일 등)입니다. 목록의 [`visible_entries`]와 같은 기준입니다.
    async fn lookup(&self, parent_id: &str, name: &str) -> Result<Option<DriveFile>> {
        if let Some(f) = self.just_created(parent_id, name).await {
            return Ok(Some(f));
        }
        let q = format!(
            "{} in parents and name = {} and trashed = false",
            quote(parent_id),
            quote(name)
        );
        let page = self.list_page(&q, "10", None).await?;
        // 서버 검색은 대소문자 처리 방식이 문서화되어 있지 않아 정확히 같은 이름만 받습니다.
        let mut same: Vec<DriveFile> = page.files.into_iter().filter(|f| f.name == name).collect();
        if same.is_empty() {
            return Ok(None);
        }
        let pick = same.iter().position(|f| f.entry().is_some()).unwrap_or(0);
        Ok(Some(same.swap_remove(pick)))
    }

    fn cached_dir(&self, path: &RemotePath) -> Option<String> {
        if path.is_root() {
            return Some(self.inner.root_id.clone());
        }
        self.inner.dirs.lock().unwrap().get(path).cloned()
    }

    fn remember_dir(&self, path: &RemotePath, id: &str) {
        if !path.is_root() {
            self.inner
                .dirs
                .lock()
                .unwrap()
                .insert(path.clone(), id.to_owned());
        }
    }

    fn remember_recent(&self, path: &RemotePath, f: &DriveFile, parent_id: &str) {
        let mut recent = self.inner.recent.lock().unwrap();
        recent.retain(|_, (_, _, at)| at.elapsed() < RECENT_TTL);
        if !f.is_folder() && f.entry().is_some() {
            let now = Instant::now();
            recent.insert(path.clone(), (f.clone(), parent_id.to_owned(), now));
            self.inner
                .known
                .lock()
                .unwrap()
                .insert(path.clone(), (f.id.clone(), now));
        }
    }

    fn recent_file(&self, path: &RemotePath) -> Option<(DriveFile, String)> {
        let recent = self.inner.recent.lock().unwrap();
        recent
            .get(path)
            .filter(|(_, _, at)| at.elapsed() < RECENT_TTL)
            .map(|(f, parent_id, _)| (f.clone(), parent_id.clone()))
    }

    fn known_id(&self, path: &RemotePath) -> Option<String> {
        let known = self.inner.known.lock().unwrap();
        known
            .get(path)
            .filter(|(_, at)| at.elapsed() < KNOWN_TTL)
            .map(|(id, _)| id.clone())
    }

    /// `since`에 요청한 폴더 목록의 파일 ID를 기억합니다. 그 뒤에 알아낸 ID는 더 새로우므로 유지합니다.
    fn remember_listed(&self, dir: &RemotePath, files: &[(DriveFile, Entry)], since: Instant) {
        let mut known = self.inner.known.lock().unwrap();
        known.retain(|p, (_, at)| {
            at.elapsed() < KNOWN_TTL && (*at > since || p.parent().as_ref() != Some(dir))
        });
        for (f, e) in files.iter().filter(|(_, e)| !e.is_dir()) {
            if let Ok(path) = dir.join(&e.name) {
                known.entry(path).or_insert_with(|| (f.id.clone(), since));
            }
        }
    }

    /// `path`와 그 하위 경로의 폴더와 파일 ID를 잊습니다.
    fn forget(&self, path: &RemotePath) {
        self.inner
            .recent
            .lock()
            .unwrap()
            .retain(|p, _| !p.starts_with(path));
        self.inner
            .known
            .lock()
            .unwrap()
            .retain(|p, _| !p.starts_with(path));
        self.inner
            .dirs
            .lock()
            .unwrap()
            .retain(|p, _| !p.starts_with(path));
    }

    /// 폴더 경로의 ID. 캐시에 없으면 루트에서 한 단계씩 찾습니다.
    async fn dir_id(&self, path: &RemotePath) -> Result<String> {
        if let Some(id) = self.cached_dir(path) {
            return Ok(id);
        }
        let mut cur = RemotePath::root();
        let mut id = self.inner.root_id.clone();
        for name in path.components() {
            cur = cur.join(name)?;
            if let Some(known) = self.cached_dir(&cur) {
                id = known;
                continue;
            }
            let f = self.lookup(&id, name).await?.ok_or(Error::NotFound)?;
            if !f.is_folder() {
                return Err(Error::NotADirectory);
            }
            self.remember_dir(&cur, &f.id);
            id = f.id;
        }
        Ok(id)
    }

    /// 경로의 Drive 항목과 부모 폴더 ID. 루트는 `None`입니다.
    async fn node(&self, path: &RemotePath) -> Result<Option<(DriveFile, String)>> {
        let (Some(parent), Some(name)) = (path.parent(), path.name()) else {
            return Ok(None);
        };
        let pid = match self.dir_id(&parent).await {
            Ok(id) => id,
            Err(Error::NotADirectory) => return Err(Error::NotFound),
            Err(e) => return Err(e),
        };
        let found = match self.lookup(&pid, name).await {
            // 캐시한 부모 ID가 다른 곳에서 지워졌으면 다시 찾습니다.
            Err(Error::NotFound) => {
                self.forget(&parent);
                let pid = self.dir_id(&parent).await?;
                return Ok(self.lookup(&pid, name).await?.map(|f| (f, pid)));
            }
            r => r?,
        };
        Ok(found.map(|f| (f, pid)))
    }

    /// 보이는 항목만 돌려줍니다. Workspace 파일 등 숨긴 항목은 없는 것으로 봅니다.
    async fn visible(&self, path: &RemotePath) -> Result<(DriveFile, String, Entry)> {
        let (f, pid) = self.node(path).await?.ok_or(Error::NotFound)?;
        let entry = f.entry().ok_or(Error::NotFound)?;
        self.remember_recent(path, &f, &pid);
        if f.is_folder() {
            self.remember_dir(path, &f.id);
        }
        Ok((f, pid, entry))
    }

    /// 파일 ID로 내용 일부를 읽습니다. 끝을 넘은 위치면 빈 값입니다.
    async fn read_media(&self, id: &str, offset: u64, len: u64) -> Result<Bytes> {
        let end = offset.saturating_add(len - 1);
        let url = self.api_url(&format!("files/{id}"), &[("alt", "media")])?;
        let resp = self
            .exec(
                || {
                    self.inner
                        .http
                        .get(url.clone())
                        .header(RANGE, format!("bytes={offset}-{end}"))
                },
                &[StatusCode::RANGE_NOT_SATISFIABLE],
            )
            .await?;
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => resp.bytes().await.map_err(net_err),
            StatusCode::RANGE_NOT_SATISFIABLE => Ok(Bytes::new()),
            _ => {
                let all = resp.bytes().await.map_err(net_err)?;
                let start = offset.min(all.len() as u64) as usize;
                let stop = offset.saturating_add(len).min(all.len() as u64) as usize;
                Ok(all.slice(start..stop))
            }
        }
    }

    async fn patch_mtime(&self, id: &str, mtime: SystemTime) -> Result<()> {
        let url = self.api_url(&format!("files/{id}"), &[("fields", "id")])?;
        let body = json_body(&serde_json::json!({ "modifiedTime": format_time(mtime)? }));
        self.exec(
            || {
                self.inner
                    .http
                    .patch(url.clone())
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.clone())
            },
            &[],
        )
        .await?;
        Ok(())
    }

    async fn trash(&self, id: &str) -> Result<()> {
        let url = self.api_url(&format!("files/{id}"), &[("fields", "id")])?;
        let body = json_body(&serde_json::json!({ "trashed": true }));
        self.exec(
            || {
                self.inner
                    .http
                    .patch(url.clone())
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.clone())
            },
            &[],
        )
        .await?;
        Ok(())
    }

    /// 새 파일이면 `parents`와 이름을, 기존 파일이면 빈 메타데이터를 보냅니다.
    fn upload_target(
        &self,
        target: &UploadTarget,
        params: &[(&str, &str)],
    ) -> Result<(reqwest::Method, Url, serde_json::Value)> {
        let (method, url, mut meta) = match &target.existing {
            Some(f) => (
                reqwest::Method::PATCH,
                self.upload_url(&format!("files/{}", f.id), params)?,
                serde_json::json!({}),
            ),
            None => (
                reqwest::Method::POST,
                self.upload_url("files", params)?,
                serde_json::json!({ "name": target.name, "parents": [target.parent_id] }),
            ),
        };
        if let Some(mtime) = target.mtime {
            meta["modifiedTime"] = format_time(mtime)?.into();
        }
        Ok((method, url, meta))
    }

    /// 대상 파일을 찾고 폴더면 거부합니다. 방금 확인한 파일이면 다시 찾지 않습니다.
    async fn upload_parent(&self, path: &RemotePath, known_new: bool) -> Result<UploadTarget> {
        let (Some(parent), Some(name)) = (path.parent(), path.name()) else {
            return Err(Error::IsADirectory);
        };
        if !known_new && let Some((f, parent_id)) = self.recent_file(path) {
            return Ok(UploadTarget {
                parent_id,
                name: name.to_owned(),
                existing: Some(f),
                recent: true,
                mtime: None,
            });
        }
        let parent_id = self.dir_id(&parent).await?;
        // 숨긴 Workspace 파일은 내용으로 덮어쓰지 않고 같은 이름의 새 파일을 만듭니다.
        let existing = if known_new {
            self.just_created(&parent_id, name).await
        } else {
            self.lookup(&parent_id, name)
                .await?
                .filter(|f| f.entry().is_some())
        };
        if existing.as_ref().is_some_and(DriveFile::is_folder) {
            return Err(Error::IsADirectory);
        }
        Ok(UploadTarget {
            parent_id,
            name: name.to_owned(),
            existing,
            recent: false,
            mtime: None,
        })
    }

    /// 올린 결과를 확인합니다. 다시 찾지 않고 올렸는데 그사이 다른 곳에서 지우거나 옮긴 파일이었으면
    /// `None`이며, 새로 찾아 다시 올려야 합니다.
    fn uploaded(
        &self,
        path: &RemotePath,
        target: &UploadTarget,
        result: Result<DriveFile>,
    ) -> Result<Option<Entry>> {
        let moved = match (&result, &target.existing) {
            (Ok(now), Some(before)) if target.recent => {
                now.trashed == Some(true)
                    || now.name != before.name
                    || now.parents != before.parents
            }
            (Err(Error::NotFound), _) => target.recent,
            _ => false,
        };
        if moved {
            tracing::debug!(%path, "올리는 동안 원격 파일이 옮겨져 다시 찾습니다");
            self.forget(path);
            return Ok(None);
        }
        let file = result?;
        self.remember_recent(path, &file, &target.parent_id);
        self.remember_file(path, &file).map(Some)
    }

    /// 새 파일을 만드는 마지막 요청을 보냅니다. 호출자가 중간에 그만두어도 서버는 파일을 만들 수 있으므로,
    /// 요청은 끝까지 보내고 같은 이름을 찾는 다음 작업이 [`Self::just_created`]로 결과를 기다립니다.
    /// Drive는 같은 이름을 허용하므로 기다리지 않으면 파일이 둘이 되거나 지운 파일이 되살아납니다.
    async fn create_file(
        &self,
        target: &UploadTarget,
        request: impl Future<Output = Result<DriveFile>> + Send + 'static,
    ) -> Result<DriveFile> {
        if target.existing.is_some() {
            return request.await;
        }
        let key = (target.parent_id.clone(), target.name.clone());
        let (tx, rx) = watch::channel(None);
        self.inner
            .creating
            .lock()
            .unwrap()
            .insert(key.clone(), rx.clone());
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let result = request.await;
            if let Ok(f) = &result {
                tx.send_replace(Some(f.clone()));
            }
            let mut creating = inner.creating.lock().unwrap();
            if creating.get(&key).is_some_and(|c| c.same_channel(&rx)) {
                creating.remove(&key);
            }
            result
        })
        .await
        .map_err(|_| Error::Cancelled)?
    }

    /// 같은 이름의 새 파일을 만드는 요청이 진행 중이면 끝날 때까지 기다려 만든 파일을 돌려줍니다.
    async fn just_created(&self, parent_id: &str, name: &str) -> Option<DriveFile> {
        let key = (parent_id.to_owned(), name.to_owned());
        let mut creating = self.inner.creating.lock().unwrap().get(&key).cloned()?;
        while creating.changed().await.is_ok() {}
        creating.borrow().clone()
    }

    async fn upload_multipart(&self, target: &UploadTarget, data: Bytes) -> Result<DriveFile> {
        let params = [("uploadType", "multipart"), ("fields", FILE_FIELDS)];
        let (method, url, meta) = self.upload_target(target, &params)?;
        let boundary = format!("expandrv-{}", oauth::random_token(18)?);
        let mut body = BytesMut::with_capacity(data.len() + 512);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n\
                 --{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let body = body.freeze();
        let content_type = format!("multipart/related; boundary={boundary}");
        let be = self.clone();
        self.create_file(target, async move {
            let resp = be
                .exec(
                    || {
                        be.inner
                            .http
                            .request(method.clone(), url.clone())
                            .header(CONTENT_TYPE, &content_type)
                            .header(CONTENT_LENGTH, body.len())
                            .body(body.clone())
                    },
                    &[],
                )
                .await?;
            parse_json(resp).await
        })
        .await
    }

    async fn upload_all(
        &self,
        path: &RemotePath,
        target: &UploadTarget,
        source: &WriteSource,
    ) -> Result<DriveFile> {
        let size = source.len();
        if size <= MULTIPART_MAX as u64 {
            let data = read_source(source, 0, size).await?;
            return self.upload_multipart(target, data).await;
        }
        if target.existing.is_none() {
            // 마지막 조각을 받아야 파일이 생기므로 앞부분은 언제든 멈출 수 있습니다.
            let mut upload = DriveUpload::new(self, path, target.clone(), Some(size));
            let head = (size - 1) / CHUNK as u64 * CHUNK as u64;
            if head > 0 {
                let body = match source {
                    WriteSource::Bytes(b) => Body::from(b.slice(..head as usize)),
                    WriteSource::File { path: src, .. } => file_body(src, head).await?,
                };
                upload.send(body, head, None).await?;
            }
            let rest = read_source(source, head, size - head).await?;
            return upload.commit(rest).await;
        }
        let session = self.start_session(target, Some(size)).await?;
        let body = match source {
            WriteSource::Bytes(b) => Body::from(b.clone()),
            WriteSource::File { path: src, .. } => file_body(src, size).await?,
        };
        let rb = self
            .inner
            .http
            .put(session)
            .header(CONTENT_LENGTH, size)
            .body(body);
        parse_json(self.exec_once(rb, &[]).await?).await
    }

    /// 재개 가능 업로드 세션을 열고 세션 주소를 돌려줍니다.
    async fn start_session(&self, target: &UploadTarget, size: Option<u64>) -> Result<Url> {
        let params = [("uploadType", "resumable"), ("fields", FILE_FIELDS)];
        let (method, url, meta) = self.upload_target(target, &params)?;
        let meta = json_body(&meta);
        let resp = self
            .exec(
                || {
                    let mut rb = self
                        .inner
                        .http
                        .request(method.clone(), url.clone())
                        .header(CONTENT_TYPE, "application/json; charset=UTF-8")
                        .header("X-Upload-Content-Type", "application/octet-stream")
                        .body(meta.clone());
                    if let Some(n) = size {
                        rb = rb.header("X-Upload-Content-Length", n);
                    }
                    rb
                },
                &[],
            )
            .await?;
        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| Error::Protocol("업로드 세션 주소가 없습니다".into()))?;
        let session = Url::parse(location)
            .map_err(|_| Error::Protocol("업로드 세션 주소가 올바르지 않습니다".into()))?;
        // 세션 주소가 API와 다른 호스트로 가면 토큰을 보내지 않도록 거부합니다.
        let upload = Url::parse(&self.inner.ep.upload)
            .map_err(|e| Error::Config(format!("업로드 주소 오류: {e}")))?;
        if session.scheme() != upload.scheme() || session.host_str() != upload.host_str() {
            return Err(Error::Protocol(
                "업로드 세션 주소의 호스트가 예상과 다릅니다".into(),
            ));
        }
        Ok(session)
    }

    fn remember_file(&self, path: &RemotePath, f: &DriveFile) -> Result<Entry> {
        let mut e = f.entry().ok_or_else(|| {
            Error::Protocol("업로드한 파일을 파일 시스템 항목으로 볼 수 없습니다".into())
        })?;
        if let Some(name) = path.name() {
            e.name = name.to_owned();
        }
        Ok(e)
    }
}

fn http_client(proxy: Option<&Proxy>) -> Result<reqwest::Client> {
    crate::install_crypto_provider();
    let mut b = reqwest::Client::builder();
    if let Some(p) = proxy {
        b = b.proxy(p.reqwest()?);
    }
    b.user_agent(concat!("ExpanDrv/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(120))
        // 재개 업로드의 308 응답을 리디렉션으로 따르지 않고, 토큰을 다른 호스트로 보내지 않습니다.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Error::Config(format!("HTTP 클라이언트 생성 실패: {e}")))
}

/// 로그인에 쓸 HTTP 클라이언트. 드라이브의 프록시 설정을 따릅니다.
pub fn sign_in_client(
    proxy: Option<&expandrv_core::config::ProxyConfig>,
    secrets: &dyn SecretResolver,
) -> Result<reqwest::Client> {
    let proxy = proxy.map(|p| Proxy::from_config(p, secrets)).transpose()?;
    http_client(proxy.as_ref())
}

/// 로그인 직후 계정 이메일을 확인합니다. 실패하면 `None`입니다.
pub async fn account_for(
    http: &reqwest::Client,
    client: &OAuthClient,
    auth: &oauth::Authorization,
) -> Option<String> {
    let cfg = GoogleDriveConfig {
        client_id: client.id.clone(),
        client_secret: None,
        refresh_token: expandrv_core::config::SecretSource::Env { var: String::new() },
        shared_drive_id: None,
        root_folder_id: None,
        account: None,
    };
    let be = GoogleDriveBackend::build(
        &cfg,
        http.clone(),
        auth.refresh_token.clone(),
        client.secret.clone(),
        Endpoints::default(),
    )
    .ok()?;
    *be.inner.token.lock().await =
        Some((auth.access_token.clone(), Instant::now() + auth.expires_in));
    be.account_email().await.ok().flatten()
}

/// 요청을 보내고 응답 머리글까지 걸린 시간을 남깁니다. 주소에는 파일 이름과 ID가 있어 기록하지 않습니다.
async fn send_logged(rb: RequestBuilder) -> reqwest::Result<Response> {
    let (client, req) = rb.build_split();
    let req = req?;
    let method = req.method().clone();
    let started = Instant::now();
    let sent = client.execute(req).await;
    tracing::debug!(
        %method,
        status = sent.as_ref().ok().map(|r| r.status().as_u16()),
        ms = started.elapsed().as_millis() as u64,
        "Google Drive 요청"
    );
    sent
}

/// 파일 앞에서 `len`바이트를 흘려보내는 요청 본문
async fn file_body(path: &std::path::Path, len: u64) -> Result<Body> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path).await?;
    Ok(Body::wrap_stream(tokio_util::io::ReaderStream::new(
        file.take(len),
    )))
}

/// 올릴 내용의 일부를 메모리로 읽습니다. 파일이 짧아졌으면 실패합니다.
async fn read_source(source: &WriteSource, offset: u64, len: u64) -> Result<Bytes> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    match source {
        WriteSource::Bytes(b) => Ok(b.slice(offset as usize..(offset + len) as usize)),
        WriteSource::File { path, .. } => {
            let mut file = tokio::fs::File::open(path).await?;
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let mut data = vec![0; len as usize];
            file.read_exact(&mut data).await?;
            Ok(data.into())
        }
    }
}

async fn parse_json<T: serde::de::DeserializeOwned>(resp: Response) -> Result<T> {
    let bytes = resp.bytes().await.map_err(net_err)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::Protocol(format!("Google Drive 응답을 해석하지 못했습니다: {e}")))
}

async fn backoff(attempt: u32) {
    let ms = 500u64 << attempt.min(5);
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// 보이는 항목 중 같은 이름은 첫 번째(가장 최근 수정)만 남깁니다.
pub(crate) fn visible_entries(files: Vec<DriveFile>) -> Vec<(DriveFile, Entry)> {
    let mut seen = HashSet::new();
    files
        .into_iter()
        .filter_map(|f| f.entry().map(|e| (f, e)))
        .filter(|(f, _)| seen.insert(f.name.clone()))
        .collect()
}

#[async_trait]
impl Backend for GoogleDriveBackend {
    fn kind(&self) -> &'static str {
        "gdrive"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            range_read: true,
            set_mtime: true,
            rename_dir: true,
            case_sensitive: true,
            sequential_transfer: false,
            streaming_upload: true,
            random_write: false,
            slow_requests: true,
            parallel_requests: PARALLEL_REQUESTS,
        }
    }

    fn normalize_mtime(&self, mtime: SystemTime) -> SystemTime {
        // Drive는 밀리초까지 저장합니다.
        jiff::Timestamp::try_from(mtime)
            .ok()
            .and_then(|t| t.round(jiff::Unit::Millisecond).ok())
            .map(SystemTime::from)
            .unwrap_or(mtime)
    }

    async fn stat(&self, path: &RemotePath) -> Result<Entry> {
        if path.is_root() {
            return Ok(Entry::dir(""));
        }
        Ok(self.visible(path).await?.2)
    }

    async fn list(&self, path: &RemotePath) -> Result<Vec<Entry>> {
        let id = match self.dir_id(path).await {
            Ok(id) => id,
            Err(Error::NotFound) if !path.is_root() => {
                // 다른 곳에서 옮겨진 폴더일 수 있어 한 번 더 찾습니다.
                self.forget(path);
                self.dir_id(path).await?
            }
            Err(e) => return Err(e),
        };
        let q = format!("{} in parents and trashed = false", quote(&id));
        let since = Instant::now();
        let mut files = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = self.list_page(&q, PAGE_SIZE, token.as_deref()).await?;
            files.extend(page.files);
            match page.next_page_token {
                Some(t) if !t.is_empty() => token = Some(t),
                _ => break,
            }
        }
        let visible = visible_entries(files);
        self.remember_listed(path, &visible, since);
        {
            let mut dirs = self.inner.dirs.lock().unwrap();
            dirs.retain(|p, _| p.parent().as_ref() != Some(path));
            for (f, e) in &visible {
                if e.is_dir()
                    && let Ok(child) = path.join(&e.name)
                {
                    dirs.insert(child, f.id.clone());
                }
            }
        }
        Ok(visible.into_iter().map(|(_, e)| e).collect())
    }

    async fn read_range(&self, path: &RemotePath, offset: u64, len: u64) -> Result<Bytes> {
        if len == 0 {
            return Ok(Bytes::new());
        }
        if let Some(id) = self.known_id(path) {
            match self.read_media(&id, offset, len).await {
                // 그사이 원격에서 완전히 지워진 파일이면 이름으로 다시 찾습니다.
                Err(Error::NotFound) => self.forget(path),
                r => return r,
            }
        }
        let (f, _, e) = self.visible(path).await?;
        if e.is_dir() {
            return Err(Error::IsADirectory);
        }
        if offset >= e.size {
            return Ok(Bytes::new());
        }
        self.read_media(&f.id, offset, len).await
    }

    async fn put(&self, path: &RemotePath, source: WriteSource) -> Result<Option<Entry>> {
        self.put_with_mtime(path, source, None).await
    }

    async fn put_with_mtime(
        &self,
        path: &RemotePath,
        source: WriteSource,
        mtime: Option<SystemTime>,
    ) -> Result<Option<Entry>> {
        let mut target = self.upload_parent(path, false).await?;
        target.mtime = mtime;
        let result = self.upload_all(path, &target, &source).await;
        if let Some(entry) = self.uploaded(path, &target, result)? {
            return Ok(Some(entry));
        }
        let mut target = self.upload_parent(path, false).await?;
        target.mtime = mtime;
        let result = self.upload_all(path, &target, &source).await;
        self.uploaded(path, &target, result)
    }

    async fn begin_upload(
        &self,
        path: &RemotePath,
        hint: UploadHint,
    ) -> Result<Box<dyn UploadSession>> {
        let target = self.upload_parent(path, hint.new_file).await?;
        Ok(Box::new(DriveUpload::new(self, path, target, hint.size)))
    }

    async fn mkdir(&self, path: &RemotePath) -> Result<Entry> {
        let (Some(parent), Some(name)) = (path.parent(), path.name()) else {
            return Err(Error::AlreadyExists);
        };
        let pid = self.dir_id(&parent).await?;
        if self.lookup(&pid, name).await?.is_some() {
            return Err(Error::AlreadyExists);
        }
        let url = self.api_url("files", &[("fields", FILE_FIELDS)])?;
        let body = json_body(&serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [pid],
        }));
        let f: DriveFile = self
            .json(|| {
                self.inner
                    .http
                    .post(url.clone())
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.clone())
            })
            .await?;
        self.remember_dir(path, &f.id);
        f.entry()
            .ok_or_else(|| Error::Protocol("만든 폴더를 확인하지 못했습니다".into()))
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        if from.is_root() || to.is_root() {
            return Err(Error::InvalidPath("루트는 이름을 바꿀 수 없습니다".into()));
        }
        if from == to {
            return Ok(());
        }
        if to.starts_with(from) {
            return Err(Error::InvalidPath(
                "폴더를 자기 하위 폴더로 옮길 수 없습니다".into(),
            ));
        }
        let (src, src_parent, _) = self.visible(from).await?;
        let (Some(to_parent), Some(to_name)) = (to.parent(), to.name()) else {
            return Err(Error::InvalidPath("대상 경로가 올바르지 않습니다".into()));
        };
        let dst_parent = self.dir_id(&to_parent).await?;
        // 숨긴 Workspace 파일은 대상으로 보지 않아 휴지통으로 옮기지 않습니다.
        if let Some(existing) = self.lookup(&dst_parent, to_name).await?
            && existing.id != src.id
            && existing.entry().is_some()
        {
            if !replace {
                return Err(Error::AlreadyExists);
            }
            if existing.is_folder() {
                return Err(Error::IsADirectory);
            }
            self.trash(&existing.id).await?;
        }
        let mut params = vec![("fields", "id")];
        if dst_parent != src_parent {
            params.push(("addParents", dst_parent.as_str()));
            params.push(("removeParents", src_parent.as_str()));
        }
        let url = self.api_url(&format!("files/{}", src.id), &params)?;
        let body = json_body(&serde_json::json!({ "name": to_name }));
        self.exec(
            || {
                self.inner
                    .http
                    .patch(url.clone())
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.clone())
            },
            &[],
        )
        .await?;
        self.forget(from);
        self.forget(to);
        if src.is_folder() {
            self.remember_dir(to, &src.id);
        }
        Ok(())
    }

    async fn delete(&self, path: &RemotePath, kind: EntryKind) -> Result<()> {
        if path.is_root() {
            return Err(Error::InvalidPath("루트는 삭제할 수 없습니다".into()));
        }
        let (f, _, _) = self.visible(path).await?;
        match (kind, f.is_folder()) {
            (EntryKind::File, true) => return Err(Error::IsADirectory),
            (EntryKind::Dir, false) => return Err(Error::NotADirectory),
            (EntryKind::Dir, true) => {
                // 목록에서 숨긴 Workspace 파일도 지워지지 않도록 모든 하위 항목을 셉니다.
                let q = format!("{} in parents and trashed = false", quote(&f.id));
                if !self.list_page(&q, "1", None).await?.files.is_empty() {
                    return Err(Error::DirectoryNotEmpty);
                }
            }
            (EntryKind::File, false) => {}
        }
        self.trash(&f.id).await?;
        self.forget(path);
        Ok(())
    }

    async fn set_mtime(&self, path: &RemotePath, mtime: SystemTime) -> Result<()> {
        // 방금 올린 큰 파일의 시각을 정할 때 이름으로 다시 찾지 않습니다.
        if let Some((f, _)) = self.recent_file(path) {
            match self.patch_mtime(&f.id, mtime).await {
                Err(Error::NotFound) => self.forget(path),
                r => return r,
            }
        }
        let (f, _, _) = self.visible(path).await?;
        self.patch_mtime(&f.id, mtime).await
    }

    async fn quota(&self) -> Result<Quota> {
        if self.inner.shared_drive.is_some() {
            return Ok(Quota::default());
        }
        let url = self.api_url("about", &[("fields", "storageQuota(limit,usage)")])?;
        let about: About = self.json(|| self.inner.http.get(url.clone())).await?;
        let q = about.storage_quota.unwrap_or(StorageQuota {
            limit: None,
            usage: None,
        });
        let total = q.limit.as_deref().and_then(|v| v.parse::<u64>().ok());
        let used = q.usage.as_deref().and_then(|v| v.parse::<u64>().ok());
        Ok(Quota {
            total,
            used,
            free: total.zip(used).map(|(t, u)| t.saturating_sub(u)),
        })
    }
}

/// 올릴 대상
#[derive(Clone)]
struct UploadTarget {
    parent_id: String,
    name: String,
    existing: Option<DriveFile>,
    /// `existing`을 다시 조회하지 않고 방금 확인한 값으로 썼는지 여부
    recent: bool,
    /// 내용과 함께 기록할 수정 시각. 세션을 열거나 한 요청으로 올릴 때 보냅니다.
    mtime: Option<SystemTime>,
}

/// 재개 가능 업로드 세션. 순차 쓰기만 받고 8MiB 조각을 모아 보냅니다.
struct DriveUpload {
    backend: GoogleDriveBackend,
    path: RemotePath,
    target: UploadTarget,
    /// 열 때 알려 준 전체 크기
    size: Option<u64>,
    /// 첫 조각을 보낼 때 엽니다. 작은 파일은 세션 없이 한 요청으로 확정합니다.
    session: Option<Url>,
    buf: BytesMut,
    /// 서버가 받은 바이트 수
    sent: u64,
}

impl DriveUpload {
    fn new(
        backend: &GoogleDriveBackend,
        path: &RemotePath,
        target: UploadTarget,
        size: Option<u64>,
    ) -> Self {
        Self {
            backend: backend.clone(),
            path: path.clone(),
            target,
            size,
            session: None,
            buf: BytesMut::new(),
            sent: 0,
        }
    }

    /// `len`바이트 조각 하나를 보냅니다. `total`이 있으면 마지막 조각입니다.
    async fn send(&mut self, data: Body, len: u64, total: Option<u64>) -> Result<Response> {
        let session = match &self.session {
            Some(url) => url.clone(),
            None => {
                let url = self
                    .backend
                    .start_session(&self.target, total.or(self.size))
                    .await?;
                self.session.insert(url).clone()
            }
        };
        let total_text = total.map_or("*".to_owned(), |t| t.to_string());
        let range = if len == 0 {
            format!("bytes */{total_text}")
        } else {
            format!("bytes {}-{}/{total_text}", self.sent, self.sent + len - 1)
        };
        let rb = self
            .backend
            .inner
            .http
            .put(session)
            .header(CONTENT_LENGTH, len)
            .header(CONTENT_RANGE, range)
            .body(data);
        let resp = self
            .backend
            .exec_once(rb, &[StatusCode::PERMANENT_REDIRECT])
            .await?;
        if total.is_none() {
            if resp.status() != StatusCode::PERMANENT_REDIRECT {
                return Err(Error::Protocol(
                    "업로드 조각 응답이 올바르지 않습니다".into(),
                ));
            }
            // 서버가 받은 범위(`bytes=0-N`)가 보낸 만큼인지 확인합니다.
            let got = resp
                .headers()
                .get(RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('-').next())
                .and_then(|v| v.parse::<u64>().ok())
                .map(|last| last + 1);
            if got != Some(self.sent + len) {
                return Err(Error::Protocol(
                    "Google Drive가 업로드 조각 일부만 받았습니다".into(),
                ));
            }
        }
        self.sent += len;
        Ok(resp)
    }

    /// 마지막 조각을 보내 세션을 확정합니다.
    async fn commit(mut self, rest: Bytes) -> Result<DriveFile> {
        let (backend, target) = (self.backend.clone(), self.target.clone());
        backend
            .create_file(&target, async move {
                let len = rest.len() as u64;
                let total = self.sent + len;
                let resp = self.send(rest.into(), len, Some(total)).await?;
                if resp.status() == StatusCode::PERMANENT_REDIRECT {
                    return Err(Error::Protocol(
                        "Google Drive가 업로드를 확정하지 않았습니다".into(),
                    ));
                }
                parse_json(resp).await
            })
            .await
    }
}

#[async_trait]
impl UploadSession for DriveUpload {
    async fn write(&mut self, offset: u64, data: Bytes) -> Result<()> {
        if offset != self.sent + self.buf.len() as u64 {
            return Err(Error::Unsupported("Google Drive 순서 밖 쓰기"));
        }
        self.buf.extend_from_slice(&data);
        while self.buf.len() >= CHUNK {
            let chunk = self.buf.split_to(CHUNK).freeze();
            self.send(chunk.into(), CHUNK as u64, None).await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        // 재개 업로드는 256KiB 배수 조각만 중간에 보낼 수 있습니다. 남은 데이터는 확정할 때 보냅니다.
        Ok(())
    }

    fn set_mtime(&mut self, mtime: SystemTime) {
        self.target.mtime = Some(mtime);
    }

    async fn finish(mut self: Box<Self>) -> Result<Option<Entry>> {
        let rest = std::mem::take(&mut self.buf).freeze();
        let (backend, path, target) =
            (self.backend.clone(), self.path.clone(), self.target.clone());
        let result = if self.session.is_none() && rest.len() <= MULTIPART_MAX {
            backend.upload_multipart(&target, rest).await
        } else {
            self.commit(rest).await
        };
        match backend.uploaded(&path, &target, result)? {
            Some(entry) => Ok(Some(entry)),
            // VFS가 보관한 전체 내용으로 다시 올립니다.
            None => Err(Error::Protocol(
                "올리는 동안 원격 파일이 옮겨졌습니다".into(),
            )),
        }
    }

    async fn abort(self: Box<Self>) {
        // 세션을 취소합니다(성공하면 499). 실패해도 세션은 일주일 뒤 만료됩니다.
        let Some(session) = self.session else {
            return;
        };
        let rb = self.backend.inner.http.delete(session);
        if let Err(e) = rb.send().await {
            tracing::debug!(error = %net_err(e), "Google Drive 업로드 세션 취소 실패");
        }
    }
}

/// 로그인에 쓰는 HTTP 클라이언트 형식(호출자가 reqwest에 직접 의존하지 않게 합니다)
pub type HttpClient = reqwest::Client;
