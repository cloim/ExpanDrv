//! 화면이 호출하는 명령. 목록은 build.rs의 COMMANDS와 capabilities/main.json에 같게 둡니다.

use crate::agent::{self, Result};
use crate::drives::{self, BackendInput, DriveDetail, DrivePatch, NewDrive, ProxyInput, Secret};
use expandrv_core::RemotePath;
use expandrv_core::config::{
    BackendConfig, Config, NotificationConfig, ProxyConfig, SecretResolver,
};
use expandrv_core::ftps::{FtpCertificateError, FtpEndpoint, FtpTrustedCertificate};
use expandrv_ipc::{AgentStatus, DriveState, Request};
use expandrv_secrets::{CredentialStore, Secrets};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::State;

/// 연결 확인 제한 시간
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const PRIVACY_URL: &str = "https://expandrv.cloimism.com/privacy/";
const NEW_FTP_SCOPE: &str = "\0new-ftp";

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum ConnectionError {
    Certificate(Box<FtpCertificateError>),
    Message(String),
}

impl From<String> for ConnectionError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for ConnectionError {
    fn from(message: &str) -> Self {
        Self::Message(message.into())
    }
}

impl From<expandrv_core::Error> for ConnectionError {
    fn from(error: expandrv_core::Error) -> Self {
        match error {
            expandrv_core::Error::FtpCertificate(details) => Self::Certificate(details),
            other => Self::Message(other.to_string()),
        }
    }
}

pub type ConnectionResult<T> = std::result::Result<T, ConnectionError>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CertificateApproval {
    pub endpoint: FtpEndpoint,
    pub sha256: String,
    pub previous_sha256: Option<String>,
}

pub struct Paths {
    pub config: PathBuf,
    pub pipe: String,
    pub cli: PathBuf,
    pub log_dir: PathBuf,
}

impl Paths {
    /// CLI와 같은 기본 위치를 씁니다. `EXPANDRV_PIPE`, `EXPANDRV_CLI`로 바꿀 수 있습니다(개발과 테스트용).
    pub fn detect() -> std::result::Result<Self, String> {
        let env_dir = |var: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .ok_or_else(|| format!("{var} 환경 변수가 없습니다"))
        };
        let pipe = match std::env::var("EXPANDRV_PIPE") {
            Ok(p) => p,
            Err(_) => expandrv_ipc::default_pipe_name().map_err(|e| e.to_string())?,
        };
        let cli = match std::env::var_os("EXPANDRV_CLI") {
            Some(p) => PathBuf::from(p),
            None => std::env::current_exe()
                .map_err(|e| e.to_string())?
                .with_file_name("expandrv.exe"),
        };
        Ok(Self {
            config: expandrv_core::config::default_config_path().map_err(|e| e.to_string())?,
            pipe,
            cli,
            log_dir: env_dir("LOCALAPPDATA")?.join("ExpanDrv").join("logs"),
        })
    }
}

pub struct AppState {
    pub paths: Paths,
    /// 설정 파일 읽기, 고치기, 쓰기를 한 번에 하나만 합니다.
    pub config_lock: Mutex<()>,
    pub google: GoogleAuth,
    pub certificates: Mutex<HashMap<String, (Instant, Box<FtpCertificateError>)>>,
}

/// 브라우저 로그인 상태. 받은 갱신 토큰은 이 프로세스 메모리에만 두고 화면에는 표식만 줍니다.
#[derive(Default)]
pub struct GoogleAuth {
    sessions: Mutex<HashMap<String, drives::GoogleLogin>>,
    next: std::sync::atomic::AtomicU64,
    /// 진행 중인 로그인. 새 로그인이나 취소가 오면 멈춥니다.
    pending: Mutex<Option<tokio::task::AbortHandle>>,
}

impl GoogleAuth {
    fn cancel(&self) -> bool {
        match self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            Some(h) => {
                h.abort();
                true
            }
            None => false,
        }
    }

    /// 화면이 보낸 표식으로 로그인 결과를 붙입니다.
    fn attach(&self, backend: &mut BackendInput) -> Result<()> {
        if let BackendInput::Gdrive { session, login, .. } = backend {
            *login = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(session.as_str())
                .cloned();
            if login.is_none() {
                return Err("Google 계정으로 다시 로그인하세요".into());
            }
        }
        Ok(())
    }

    fn forget(&self, session: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session);
    }
}

impl AppState {
    fn observe<T>(&self, scope: &str, result: ConnectionResult<T>) -> ConnectionResult<T> {
        if let Err(ConnectionError::Certificate(error)) = &result {
            let mut observed = self.certificates.lock().unwrap_or_else(|e| e.into_inner());
            observed.retain(|_, (time, _)| time.elapsed() < Duration::from_secs(600));
            observed.insert(scope.to_owned(), (Instant::now(), error.clone()));
        }
        result
    }

    fn certificate_for(&self, scope: &str) -> Option<Box<FtpCertificateError>> {
        self.certificates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(scope)
            .filter(|(time, _)| time.elapsed() < Duration::from_secs(600))
            .map(|(_, error)| error.clone())
    }

    fn edit<T>(&self, f: impl FnOnce(&Path) -> expandrv_core::Result<T>) -> Result<T> {
        let _g = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        f(&self.paths.config).map_err(|e| e.to_string())
    }

    fn load(&self) -> Result<Config> {
        self.edit(Config::load)
    }

    /// 드라이브별 캐시 폴더를 모아 둔 곳(`%LOCALAPPDATA%\ExpanDrv\cache`)
    fn cache_root(&self) -> Result<PathBuf> {
        let data = self.paths.log_dir.parent();
        Ok(data.ok_or("캐시 위치를 확인하세요")?.join("cache"))
    }

    /// 설정을 바꾼 뒤 실행 중인 에이전트가 있으면 다시 읽게 합니다.
    async fn reload(&self) -> Result<()> {
        if let Some(mut link) = agent::connect(&self.paths.pipe).await? {
            link.call_ok(&Request::Reload)
                .await
                .map_err(|e| format!("저장했지만 에이전트 설정 갱신에 실패했습니다: {e}"))?;
        }
        Ok(())
    }

    async fn start_agent(&self) -> Result<agent::Link> {
        let p = &self.paths;
        let mut link = agent::start(&p.pipe, &p.config, &p.cli, &p.log_dir).await?;
        // 이미 떠 있던 에이전트도 최신 설정을 쓰게 합니다.
        link.call_ok(&Request::Reload).await?;
        Ok(link)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveRow {
    pub id: String,
    pub label: String,
    pub mount_point: String,
    pub backend: String,
    /// `mounted`, `unmounted`, `failed`
    pub state: &'static str,
    pub message: Option<String>,
    pub certificate_error: Option<Box<FtpCertificateError>>,
    /// 업로드가 끝나지 않은 파일 전체 수
    pub pending_uploads: u64,
    /// 그중 전송 중이거나 닫을 때 바로 반영할 파일 수
    pub uploading: u64,
    /// 그중 마지막 시도가 실패한 파일 수
    pub failed_uploads: u64,
    /// 원격에서 받고 있는 블록 수
    pub active_downloads: u64,
    pub auto_mount: bool,
    pub read_only: bool,
    /// 설정에 없는데 에이전트가 아직 들고 있는 드라이브면 false
    pub configured: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusView {
    pub locked: bool,
    pub locking: bool,
    pub pin_configured: bool,
    pub running: bool,
    pub agent_version: Option<String>,
    pub config_error: Option<String>,
    pub drives: Vec<DriveRow>,
}

fn state_of(s: &DriveState) -> (&'static str, Option<String>) {
    match s {
        DriveState::Mounted => ("mounted", None),
        DriveState::Unmounted => ("unmounted", None),
        DriveState::Failed(m) => ("failed", Some(m.clone())),
        DriveState::CertificateFailed(error) => ("failed", Some(error.to_string())),
    }
}

/// 설정의 드라이브 목록에 에이전트 상태를 합칩니다.
pub fn merge_status(cfg: Option<&Config>, status: &AgentStatus) -> Vec<DriveRow> {
    let mut rows: Vec<DriveRow> = cfg
        .map(|c| c.drives.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|d| {
            let live = status.drives.iter().find(|s| s.id == d.id);
            let (state, message) = live.map_or(("unmounted", None), |s| state_of(&s.state));
            DriveRow {
                id: d.id.clone(),
                label: d.label.clone(),
                mount_point: d.mount_point.clone(),
                backend: d.backend.kind().to_owned(),
                state,
                message,
                certificate_error: live.and_then(|s| certificate_error(&s.state)),
                pending_uploads: live.map_or(0, |s| s.pending_uploads),
                uploading: live.map_or(0, |s| s.uploading),
                failed_uploads: live.map_or(0, |s| s.failed_uploads),
                active_downloads: live.map_or(0, |s| s.active_downloads),
                auto_mount: d.auto_mount,
                read_only: d.read_only,
                configured: true,
            }
        })
        .collect();
    for s in &status.drives {
        if rows.iter().any(|r| r.id == s.id) {
            continue;
        }
        let (state, message) = state_of(&s.state);
        rows.push(DriveRow {
            id: s.id.clone(),
            label: s.label.clone(),
            mount_point: s.mount_point.clone(),
            backend: s.backend.clone(),
            state,
            message,
            certificate_error: certificate_error(&s.state),
            pending_uploads: s.pending_uploads,
            uploading: s.uploading,
            failed_uploads: s.failed_uploads,
            active_downloads: s.active_downloads,
            auto_mount: false,
            read_only: false,
            configured: false,
        });
    }
    rows
}

fn certificate_error(state: &DriveState) -> Option<Box<FtpCertificateError>> {
    match state {
        DriveState::CertificateFailed(error) => Some(error.clone()),
        _ => None,
    }
}

pub async fn status_view(state: &AppState) -> Result<StatusView> {
    let (cfg, config_error) = match state.load() {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(e)),
    };
    let (running, agent_version, status) = match agent::connect(&state.paths.pipe).await? {
        Some(mut link) => {
            let s = link.status().await?;
            (true, Some(link.version), s)
        }
        None => {
            let configured = expandrv_secrets::lock::PinStore::new(&state.paths.config)
                .and_then(|p| p.configured())
                .map_err(|e| e.to_string())?;
            (
                false,
                None,
                AgentStatus {
                    locked: configured,
                    pin_configured: configured,
                    ..AgentStatus::default()
                },
            )
        }
    };
    Ok(StatusView {
        locked: status.locked,
        locking: status.locking,
        pin_configured: status.pin_configured,
        running,
        agent_version,
        config_error,
        drives: merge_status(cfg.as_ref(), &status),
    })
}

#[tauri::command]
pub async fn agent_status(state: State<'_, AppState>) -> Result<StatusView> {
    status_view(&state).await
}

#[tauri::command]
pub async fn mount_drive(state: State<'_, AppState>, id: String) -> ConnectionResult<()> {
    drives::check_id(&id).map_err(|e| e.to_string())?;
    if state.load()?.drive(&id).is_none() {
        return Err(format!("드라이브 {id}가 없습니다").into());
    }
    let result = state.start_agent().await?.mount(&id).await;
    state.observe(&id, result)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MountResult {
    pub id: String,
    pub error: Option<ConnectionError>,
}

/// 설정된 모든 드라이브를 마운트합니다(CLI `expandrv mount`와 같음).
#[tauri::command]
pub async fn mount_all(state: State<'_, AppState>) -> Result<Vec<MountResult>> {
    let cfg = state.load()?;
    if cfg.drives.is_empty() {
        return Err("마운트할 드라이브가 없습니다".into());
    }
    let mut link = state.start_agent().await?;
    let mut out = Vec::new();
    for d in &cfg.drives {
        out.push(MountResult {
            id: d.id.clone(),
            error: state.observe(&d.id, link.mount(&d.id).await).err(),
        });
    }
    Ok(out)
}

#[tauri::command]
pub async fn unmount_drive(state: State<'_, AppState>, id: String) -> Result<()> {
    drives::check_id(&id).map_err(|e| e.to_string())?;
    unmount(&state.paths.pipe, &id).await
}

pub async fn unmount(pipe: &str, id: &str) -> Result<()> {
    agent::require(pipe)
        .await?
        .call_ok(&Request::Unmount { id: id.to_owned() })
        .await
}

#[tauri::command]
pub async fn get_drive(state: State<'_, AppState>, id: String) -> Result<DriveDetail> {
    let cfg = state.load()?;
    let d = cfg
        .drive(&id)
        .ok_or_else(|| format!("드라이브 {id}가 없습니다"))?;
    let stored = CredentialStore
        .list(&format!("ExpanDrv/{id}/"))
        .map_err(|e| e.to_string())?;
    Ok(drives::drive_detail(d, &stored))
}

#[tauri::command]
pub async fn add_drive(
    state: State<'_, AppState>,
    mut drive: NewDrive,
    approval: Option<CertificateApproval>,
) -> ConnectionResult<String> {
    state.google.attach(&mut drive.backend)?;
    let session = match &drive.backend {
        BackendInput::Gdrive { session, .. } => Some(session.clone()),
        _ => None,
    };
    let id = if let Some(approval) = approval {
        require_unlocked(&state).await?;
        let (mut drive, pending) = drives::build_drive(drive)?;
        apply_certificate_approval(
            &mut drive.backend,
            state.certificate_for(NEW_FTP_SCOPE).as_deref(),
            &approval,
        )?;
        let secrets = drives::TypedSecrets::new(pending.clone());
        state.observe(
            NEW_FTP_SCOPE,
            probe_approval(
                &drive.backend,
                drive.proxy.as_ref(),
                &secrets,
                Some(&approval),
            )
            .await,
        )?;
        require_unlocked(&state).await?;
        state.edit(|p| drives::store_new_drive(p, &CredentialStore, drive, &pending))?
    } else {
        state.edit(|p| drives::add_drive(p, &CredentialStore, drive))?
    };
    // 저장한 갱신 토큰은 자격 증명 관리자에만 남깁니다.
    if let Some(session) = session {
        state.google.forget(&session);
    }
    state.reload().await?;
    Ok(id)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleSignIn {
    /// 드라이브 추가와 연결 확인에 넘길 로그인 표식
    pub session: String,
    pub account: Option<String>,
}

/// 기본 브라우저로 Google 로그인을 진행합니다. 루프백 리다이렉트를 받을 때까지 기다립니다.
async fn sign_in(
    state: &AppState,
    http: expandrv_backends::gdrive::HttpClient,
    // 설정에 저장할 ID. 비어 있으면 내장 클라이언트입니다.
    client_id: String,
    client_secret: Option<secrecy::SecretString>,
) -> Result<drives::GoogleLogin> {
    use expandrv_backends::gdrive::{self, oauth};
    let client = oauth::client_for(&client_id, client_secret).map_err(|e| e.to_string())?;
    let task = tokio::spawn(async move {
        let auth = oauth::sign_in(&http, &client, |url| {
            if let Err(e) = oauth::open_browser(url) {
                eprintln!("브라우저를 열지 못했습니다: {e}");
            }
        })
        .await?;
        let account = gdrive::account_for(&http, &client, &auth).await;
        Ok::<_, expandrv_core::Error>((auth.refresh_token, account))
    });
    if let Some(old) = state
        .google
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(task.abort_handle())
    {
        old.abort();
    }
    let done = task.await;
    state
        .google
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take_if(|h| h.is_finished());
    match done {
        Ok(Ok((refresh_token, account))) => Ok(drives::GoogleLogin {
            client_id,
            refresh_token,
            account,
        }),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) if e.is_cancelled() => Err("Google 로그인을 취소했습니다".into()),
        Err(e) => Err(format!("Google 로그인 작업이 중단되었습니다: {e}")),
    }
}

#[tauri::command]
pub async fn google_sign_in(
    state: State<'_, AppState>,
    client_id: String,
    client_secret: Option<Secret>,
    proxy: Option<ProxyInput>,
) -> Result<GoogleSignIn> {
    require_unlocked(&state).await?;
    let client_id = drives::check_client_id(&client_id).map_err(|e| e.to_string())?;
    let mut pending = Vec::new();
    let proxy = drives::build_proxy("google-sign-in", proxy, None, &mut pending)
        .map_err(|e| e.to_string())?;
    let http = expandrv_backends::gdrive::sign_in_client(
        proxy.as_ref(),
        &drives::TypedSecrets::new(pending),
    )
    .map_err(|e| e.to_string())?;
    let secret = client_secret.and_then(Secret::into_value);
    let login = sign_in(&state, http, client_id, secret).await?;
    let n = state
        .google
        .next
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let session = format!("google-{n}");
    let account = login.account.clone();
    state
        .google
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session.clone(), login);
    Ok(GoogleSignIn { session, account })
}

/// 클라이언트를 따로 입력하지 않고 로그인할 수 있는 빌드인지 알려 줍니다.
#[tauri::command]
pub fn google_builtin_client() -> bool {
    expandrv_backends::gdrive::oauth::builtin_client().is_some()
}

/// 개인정보처리방침을 기본 브라우저로 엽니다. 화면이 임의 주소를 열지 못하게 주소를 고정합니다.
#[tauri::command]
pub fn open_privacy_policy() -> Result<()> {
    expandrv_backends::gdrive::oauth::open_browser(PRIVACY_URL).map_err(|e| e.to_string())
}

/// 진행 중인 Google 로그인을 멈춥니다. 멈춘 로그인이 있었으면 true입니다.
#[tauri::command]
pub async fn google_cancel_sign_in(state: State<'_, AppState>) -> Result<bool> {
    Ok(state.google.cancel())
}

/// 저장한 Google Drive 드라이브에 다시 로그인해 갱신 토큰을 바꿉니다.
#[tauri::command]
pub async fn google_reauthorize(state: State<'_, AppState>, id: String) -> Result<String> {
    require_unlocked(&state).await?;
    let cfg = state.load()?;
    let d = cfg
        .drive(&id)
        .ok_or_else(|| format!("드라이브 {id}가 없습니다"))?;
    let BackendConfig::GoogleDrive(g) = &d.backend else {
        return Err("Google Drive 드라이브가 아닙니다".into());
    };
    let secret = g
        .client_secret
        .as_ref()
        .map(|s| Secrets.resolve(s))
        .transpose()
        .map_err(|e| format!("클라이언트 보안 비밀을 읽지 못했습니다: {e}"))?;
    let http = expandrv_backends::gdrive::sign_in_client(d.proxy.as_ref(), &Secrets)
        .map_err(|e| e.to_string())?;
    let login = sign_in(&state, http, g.client_id.clone(), secret).await?;
    let account = login.account.clone();
    state.edit(|p| drives::set_google_login(p, &CredentialStore, &id, login))?;
    let mounted = match agent::connect(&state.paths.pipe).await? {
        Some(mut link) => link
            .status()
            .await?
            .drives
            .iter()
            .any(|d| d.id == id && d.state == DriveState::Mounted),
        None => false,
    };
    state.reload().await?;
    let who = account.map(|a| format!(": {a}")).unwrap_or_default();
    Ok(if mounted {
        format!("다시 로그인했습니다{who} | 해제한 뒤 다시 마운트하면 적용됩니다")
    } else {
        format!("다시 로그인했습니다{who}")
    })
}

#[tauri::command]
pub async fn update_drive(state: State<'_, AppState>, id: String, patch: DrivePatch) -> Result<()> {
    state.edit(|p| drives::update_drive(p, &CredentialStore, &id, patch))?;
    state.reload().await
}

/// 공개 연결 필드를 검증하고 접속에 성공한 경우에만 저장합니다.
#[tauri::command]
pub async fn update_connection(
    state: State<'_, AppState>,
    id: String,
    fields: std::collections::BTreeMap<String, String>,
    approval: Option<CertificateApproval>,
) -> ConnectionResult<String> {
    require_unlocked(&state).await?;
    let ensure_unmounted = || async {
        if let Some(mut link) = agent::connect(&state.paths.pipe).await?
            && link
                .status()
                .await?
                .drives
                .iter()
                .any(|d| d.id == id && d.state == DriveState::Mounted)
        {
            return Err(format!("{id}를 먼저 해제한 뒤 연결 정보를 수정하세요"));
        }
        Ok(())
    };
    ensure_unmounted().await?;
    let expected = state.load()?;
    let d = expected
        .drive(&id)
        .ok_or_else(|| format!("드라이브 {id}가 없습니다"))?;
    let mut backend = drives::edited_backend(&d.backend, &fields)?;
    if let Some(approval) = &approval {
        apply_certificate_approval(
            &mut backend,
            state.certificate_for(&id).as_deref(),
            approval,
        )?;
    }
    let result = probe_approval(&backend, d.proxy.as_ref(), &Secrets, approval.as_ref()).await;
    let message = state.observe(&id, result)?;
    require_unlocked(&state).await?;
    ensure_unmounted().await?;
    let cache = state.cache_root()?.join(&id);
    state.edit(|p| {
        if drives::is_ftp_trust_change(&d.backend, &backend) {
            drives::save_ftp_trust(p, &expected, &id, backend)
        } else {
            drives::save_connection(p, &expected, &id, backend, &cache)
        }
    })?;
    state.reload().await?;
    Ok(message)
}

#[tauri::command]
pub async fn set_drive_secret(
    state: State<'_, AppState>,
    id: String,
    field: String,
    value: Secret,
) -> Result<()> {
    state.edit(|p| drives::set_drive_secret(p, &CredentialStore, &id, &field, value))?;
    state.reload().await
}

/// 마운트 중이면 거부합니다. 설정과 함께 이 드라이브의 자격 증명과 로컬 캐시도 지웁니다.
#[tauri::command]
pub async fn delete_drive(state: State<'_, AppState>, id: String) -> Result<usize> {
    if let Some(mut link) = agent::connect(&state.paths.pipe).await?
        && link
            .status()
            .await?
            .drives
            .iter()
            .any(|d| d.id == id && d.state == DriveState::Mounted)
    {
        return Err(format!("{id}가 마운트되어 있습니다. 먼저 해제하세요"));
    }
    let n = state.edit(|p| drives::delete_drive(p, &CredentialStore, &id))?;
    state.reload().await?;
    let cache_root = state.cache_root()?;
    expandrv_core::remove_drive_cache(&cache_root, &id)
        .map_err(|e| format!("드라이브는 삭제했지만 로컬 캐시를 지우지 못했습니다: {e}"))?;
    Ok(n)
}

async fn probe(
    backend: &BackendConfig,
    proxy: Option<&ProxyConfig>,
    secrets: &dyn SecretResolver,
) -> ConnectionResult<String> {
    let work = async {
        let be = expandrv_backends::connect(backend, proxy, secrets).await?;
        let n = be.list(&RemotePath::root()).await?.len();
        Ok::<_, expandrv_core::Error>(format!("연결 성공: 루트 항목 {n}개"))
    };
    match tokio::time::timeout(CHECK_TIMEOUT, work).await {
        Ok(r) => r.map_err(ConnectionError::from),
        Err(_) => Err("연결 확인 시간이 초과되었습니다".into()),
    }
}

async fn probe_approval(
    backend: &BackendConfig,
    proxy: Option<&ProxyConfig>,
    secrets: &dyn SecretResolver,
    approval: Option<&CertificateApproval>,
) -> ConnectionResult<String> {
    match probe(backend, proxy, secrets).await {
        Err(ConnectionError::Certificate(mut error)) => {
            // 재시도 중 서버 인증서가 바뀌면 실제로 저장된 이전 지문과 비교합니다.
            if let Some(approval) = approval
                && error.stage == expandrv_core::ftps::FtpTlsStage::Control
            {
                error.previous_sha256.clone_from(&approval.previous_sha256);
            }
            Err(ConnectionError::Certificate(error))
        }
        other => other,
    }
}

fn apply_certificate_approval(
    backend: &mut BackendConfig,
    observed: Option<&FtpCertificateError>,
    approval: &CertificateApproval,
) -> ConnectionResult<()> {
    let BackendConfig::Ftp(config) = backend else {
        return Err("FTPS 연결에서만 인증서를 승인할 수 있습니다".into());
    };
    let Some(observed) = observed.filter(|error| error.can_approve()) else {
        return Err("승인할 인증서를 다시 확인하세요".into());
    };
    let Some(cert) = &observed.certificate else {
        return Err("서버 인증서를 다시 확인하세요".into());
    };
    if config.endpoint() != approval.endpoint
        || observed.endpoint != approval.endpoint
        || observed.previous_sha256 != approval.previous_sha256
        || cert.sha256 != approval.sha256
    {
        return Err("연결 정보 또는 인증서가 바뀌었습니다. 다시 확인하세요".into());
    }
    let current_pin = config.pinned_cert_sha256.as_deref().or(config
        .active_trusted_cert()
        .map(|trusted| trusted.sha256.as_str()));
    if current_pin.map(|pin| pin.replace([':', '-', ' '], "").to_ascii_uppercase())
        != approval.previous_sha256
    {
        return Err("저장된 인증서가 바뀌었습니다. 다시 확인하세요".into());
    }
    config.pinned_cert_sha256 = None;
    config.trusted_cert = Some(FtpTrustedCertificate {
        sha256: cert.sha256.clone(),
        endpoint: observed.endpoint.clone(),
    });
    Ok(())
}

/// 프로필의 연결 및 캐시 설정을 유지하면서 신뢰한 리프만 바꿉니다.
#[tauri::command]
pub async fn update_ftp_trust(
    state: State<'_, AppState>,
    id: String,
    approval: Option<CertificateApproval>,
) -> ConnectionResult<()> {
    require_unlocked(&state).await?;
    let expected = state.load()?;
    let drive = expected.drive(&id).ok_or("드라이브를 찾을 수 없습니다")?;
    let mut backend = drive.backend.clone();
    let live = if let Some(mut link) = agent::connect(&state.paths.pipe).await? {
        link.status()
            .await?
            .drives
            .into_iter()
            .find(|entry| entry.id == id)
    } else {
        None
    };
    if live
        .as_ref()
        .is_some_and(|entry| entry.state == DriveState::Mounted)
    {
        return Err("마운트를 해제한 뒤 인증서 신뢰를 변경하세요".into());
    }
    if let Some(approval) = approval {
        let remembered = state.certificate_for(&id);
        let live = live
            .as_ref()
            .and_then(|entry| certificate_error(&entry.state));
        let observed = remembered
            .as_deref()
            .filter(|error| {
                error
                    .certificate
                    .as_ref()
                    .is_some_and(|cert| cert.sha256 == approval.sha256)
            })
            .or(live.as_deref());
        apply_certificate_approval(&mut backend, observed, &approval)?;
        let result =
            probe_approval(&backend, drive.proxy.as_ref(), &Secrets, Some(&approval)).await;
        state.observe(&id, result)?;
    } else if let BackendConfig::Ftp(config) = &mut backend {
        config.trusted_cert = None;
    } else {
        return Err("FTPS 프로필에서만 인증서 신뢰를 해제할 수 있습니다".into());
    }
    require_unlocked(&state).await?;
    state.edit(|p| drives::save_ftp_trust(p, &expected, &id, backend))?;
    state.reload().await?;
    Ok(())
}

/// 저장하기 전에 입력한 연결 정보로 접속과 루트 목록 조회를 확인합니다. 비밀 값은 저장하지 않습니다.
#[tauri::command]
pub async fn test_connection(
    state: State<'_, AppState>,
    backend: BackendInput,
    proxy: Option<ProxyInput>,
    approval: Option<CertificateApproval>,
) -> ConnectionResult<String> {
    require_unlocked(&state).await?;
    let mut backend = backend;
    state.google.attach(&mut backend)?;
    // 대상 이름은 메모리 안에서 참조를 잇는 데만 씁니다.
    const ID: &str = "connection-test";
    let mut pending = Vec::new();
    let mut backend = drives::build_backend(ID, backend, &mut pending)?;
    let proxy = drives::build_proxy(ID, proxy, None, &mut pending).map_err(|e| e.to_string())?;
    if let Some(approval) = &approval {
        apply_certificate_approval(
            &mut backend,
            state.certificate_for(NEW_FTP_SCOPE).as_deref(),
            approval,
        )?;
    }
    let result = probe_approval(
        &backend,
        proxy.as_ref(),
        &drives::TypedSecrets::new(pending),
        approval.as_ref(),
    )
    .await;
    state.observe(NEW_FTP_SCOPE, result)
}

/// 저장한 설정과 비밀 값으로 연결을 확인합니다(CLI `expandrv check`와 같음).
#[tauri::command]
pub async fn check_drive(state: State<'_, AppState>, id: String) -> ConnectionResult<String> {
    require_unlocked(&state).await?;
    let cfg = state.load()?;
    let d = cfg
        .drive(&id)
        .ok_or_else(|| format!("드라이브 {id}가 없습니다"))?;
    let result = probe(&d.backend, d.proxy.as_ref(), &Secrets).await;
    state.observe(&id, result)
}

/// 쓰이지 않는 드라이브 문자(Z부터). 설정에 이미 잡힌 문자는 뺍니다.
#[tauri::command]
pub async fn free_drive_letters(state: State<'_, AppState>) -> Result<Vec<String>> {
    let used = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    let cfg = state.load().unwrap_or_default();
    Ok(free_letters(used, &cfg))
}

pub fn free_letters(used_mask: u32, cfg: &Config) -> Vec<String> {
    (b'D'..=b'Z')
        .rev()
        .filter(|l| used_mask & (1 << (l - b'A')) == 0)
        .map(|l| format!("{}:", l as char))
        .filter(|mp| {
            !cfg.drives
                .iter()
                .any(|d| d.mount_point.eq_ignore_ascii_case(mp))
        })
        .collect()
}

/// 화면에 보이는 알림 대분류 설정. 설정 파일의 `[notifications]`와 같습니다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NotificationSettings {
    pub mount_status: bool,
    pub file_transfers: bool,
    pub lock_recovery: bool,
    pub auto_updater: bool,
}

impl From<NotificationConfig> for NotificationSettings {
    fn from(c: NotificationConfig) -> Self {
        Self {
            mount_status: c.mount_status,
            file_transfers: c.file_transfers,
            lock_recovery: c.lock_recovery,
            auto_updater: c.auto_updater,
        }
    }
}

impl From<NotificationSettings> for NotificationConfig {
    fn from(s: NotificationSettings) -> Self {
        Self {
            mount_status: s.mount_status,
            file_transfers: s.file_transfers,
            lock_recovery: s.lock_recovery,
            auto_updater: s.auto_updater,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    pub lock_on_session_lock: bool,
    pub idle_lock_minutes: u32,
    pub notifications: NotificationSettings,
    pub explorer_menu: bool,
    pub autostart: bool,
    pub autostart_command: Option<String>,
    pub config_path: String,
    pub log_dir: String,
    pub cli_path: String,
    pub cli_found: bool,
    pub gui_version: &'static str,
    pub agent_running: bool,
    pub agent_version: Option<String>,
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<SettingsView> {
    settings_view(&state).await
}

async fn settings_view(state: &AppState) -> Result<SettingsView> {
    let config = state.load()?;
    let p = &state.paths;
    let command = expandrv_autostart::status().map_err(|e| e.to_string())?;
    let link = agent::connect(&p.pipe).await?;
    Ok(SettingsView {
        lock_on_session_lock: config.security.lock_on_session_lock,
        idle_lock_minutes: config.security.idle_minutes,
        notifications: config.notifications.into(),
        explorer_menu: expandrv_shell::enabled().map_err(|e| e.to_string())?,
        autostart: command.is_some(),
        autostart_command: command,
        config_path: p.config.display().to_string(),
        log_dir: p.log_dir.display().to_string(),
        cli_path: p.cli.display().to_string(),
        cli_found: p.cli.is_file(),
        gui_version: env!("CARGO_PKG_VERSION"),
        agent_running: link.is_some(),
        agent_version: link.map(|l| l.version),
    })
}

/// 로그인 자동 실행(시작 앱)을 켜거나 끕니다. 등록 명령은 콘솔 창이 없는 이 GUI를
/// `--autostart`로 실행하며, GUI는 창 없이 CLI 에이전트를 띄우고 끝납니다(`expandrv autostart enable`과 같음).
#[tauri::command]
pub async fn set_autostart(state: State<'_, AppState>, enabled: bool) -> Result<SettingsView> {
    use expandrv_autostart::{disable, enable};
    let p = &state.paths;
    let r = if enabled {
        if !p.cli.is_file() {
            return Err(format!("CLI 실행 파일이 없습니다: {}", p.cli.display()));
        }
        let gui = std::env::current_exe().map_err(|e| e.to_string())?;
        let cfg = std::path::absolute(&p.config).map_err(|e| e.to_string())?;
        enable(&gui, &cfg)
    } else {
        disable()
    };
    r.map_err(|e| e.to_string())?;
    settings_view(&state).await
}

/// 모든 드라이브를 해제하고 에이전트를 끝냅니다. 실행 중이 아니었으면 false입니다.
#[tauri::command]
pub async fn stop_agent(state: State<'_, AppState>) -> Result<bool> {
    agent::stop(&state.paths.pipe).await
}

#[tauri::command]
pub async fn lock_drives(state: State<'_, AppState>) -> Result<()> {
    state.start_agent().await?.call_ok(&Request::Lock).await
}

#[tauri::command]
pub async fn unlock_drives(state: State<'_, AppState>, pin: expandrv_ipc::Pin) -> Result<()> {
    state
        .start_agent()
        .await?
        .call_ok(&Request::Unlock { pin })
        .await
}

#[tauri::command]
pub async fn set_lock_pin(
    state: State<'_, AppState>,
    current: expandrv_ipc::Pin,
    new: expandrv_ipc::Pin,
) -> Result<()> {
    state
        .start_agent()
        .await?
        .call_ok(&Request::SetPin { current, new })
        .await
}

async fn require_unlocked(state: &AppState) -> Result<()> {
    if status_view(state).await?.locked {
        Err("드라이브가 잠겨 있습니다. 먼저 잠금을 해제하세요".into())
    } else {
        Ok(())
    }
}

#[tauri::command]
pub async fn set_explorer_menu(state: State<'_, AppState>, enabled: bool) -> Result<SettingsView> {
    let gui = std::env::current_exe().map_err(|e| e.to_string())?;
    let config = state.paths.config.clone();
    tokio::task::spawn_blocking(move || {
        if enabled {
            expandrv_shell::install(&gui, &config)
        } else {
            expandrv_shell::uninstall()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    settings_view(&state).await
}

#[tauri::command]
pub async fn launch_drive(
    state: State<'_, AppState>,
    launch: State<'_, crate::launch::Launch>,
) -> Result<Option<String>> {
    let Some(path) = &launch.manage_path else {
        return Ok(None);
    };
    let config = match state.load() {
        Ok(config) => config,
        Err(_) => return Ok(None),
    };
    Ok(expandrv_shell::drive_for_path(path, &config).map(str::to_owned))
}

#[tauri::command]
pub async fn set_auto_lock(
    state: State<'_, AppState>,
    session_lock: bool,
    idle_minutes: u32,
) -> Result<SettingsView> {
    let live = status_view(&state).await?;
    if live.locked {
        return Err("자동 잠금 설정을 바꾸려면 먼저 PIN으로 잠금을 해제하세요".into());
    }
    if !live.pin_configured && idle_minutes > 0 {
        return Err("유휴 시간 자동 잠금을 사용하려면 PIN을 먼저 등록하세요".into());
    }
    state.edit(|path| {
        let mut config = Config::load(path)?;
        config.security = expandrv_core::config::SecurityConfig {
            lock_on_session_lock: session_lock,
            idle_minutes,
        };
        config.save(path)
    })?;
    state.reload().await?;
    settings_view(&state).await
}

/// 알림 대분류 표시 여부를 저장하고 실행 중인 에이전트에 바로 반영합니다.
#[tauri::command]
pub async fn set_notifications(
    state: State<'_, AppState>,
    notifications: NotificationSettings,
) -> Result<SettingsView> {
    state.edit(|path| save_notifications(path, notifications))?;
    state.reload().await?;
    settings_view(&state).await
}

pub fn save_notifications(
    path: &Path,
    notifications: NotificationSettings,
) -> expandrv_core::Result<()> {
    let mut config = Config::load(path)?;
    config.notifications = notifications.into();
    config.save(path)
}

#[cfg(test)]
mod certificate_tests {
    use super::*;
    use expandrv_core::config::FtpTls;
    use expandrv_core::ftps::{FtpCertificate, FtpCertificateIssue, FtpTlsStage};

    #[test]
    fn approval_requires_observed_leaf_and_current_profile_target() {
        let mut backend = toml::from_str::<BackendConfig>(
            r#"
type = "ftp"
host = "NAS.EXAMPLE.COM."
port = 21
tls = "explicit"
"#,
        )
        .unwrap();
        let sha256 = "AB".repeat(32);
        let endpoint = FtpEndpoint::new("nas.example.com", 21, FtpTls::Explicit);
        let problem = FtpCertificateError {
            endpoint: endpoint.clone(),
            stage: FtpTlsStage::Control,
            issues: vec![FtpCertificateIssue::UnknownIssuer],
            certificate: Some(FtpCertificate {
                sha256: sha256.clone(),
                subject: "CN=NAS".into(),
                issuer: "CN=NAS".into(),
                not_before: "2020-01-01T00:00:00Z".into(),
                not_after: "2030-01-01T00:00:00Z".into(),
                san: vec!["nas.example.com".into()],
            }),
            previous_sha256: None,
            observed_sha256: sha256.clone(),
        };
        let mut approval = CertificateApproval {
            endpoint,
            sha256,
            previous_sha256: None,
        };
        assert!(apply_certificate_approval(&mut backend, None, &approval).is_err());
        approval.endpoint.port = 990;
        assert!(apply_certificate_approval(&mut backend, Some(&problem), &approval).is_err());
        approval.endpoint.port = 21;
        let approved = approval.sha256.clone();
        approval.sha256 = "CD".repeat(32);
        assert!(apply_certificate_approval(&mut backend, Some(&problem), &approval).is_err());
        approval.sha256 = approved.clone();
        let mut data_problem = problem.clone();
        data_problem.stage = FtpTlsStage::Data;
        assert!(apply_certificate_approval(&mut backend, Some(&data_problem), &approval).is_err());
        apply_certificate_approval(&mut backend, Some(&problem), &approval).unwrap();
        let BackendConfig::Ftp(config) = &backend else {
            panic!()
        };
        assert_eq!(config.active_trusted_cert().unwrap().sha256, approved);
        assert!(apply_certificate_approval(&mut backend, Some(&problem), &approval).is_err());
    }
}
