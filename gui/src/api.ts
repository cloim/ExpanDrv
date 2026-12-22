// Rust 명령 호출. 명령 이름과 인자는 gui/src-tauri/src/commands.rs와 같게 둡니다.
import { invoke } from '@tauri-apps/api/core';

export type DriveState = 'mounted' | 'unmounted' | 'failed';
export type BackendKind = 'local' | 'webdav' | 'sftp' | 's3' | 'ftp' | 'gdrive';
export interface FtpEndpoint { host: string; port: number; tls: 'none' | 'explicit' | 'implicit' }
export type FtpCertificateIssue = 'unknownIssuer' | 'nameMismatch' | 'expired' | 'notValidYet' | 'changed' | 'malformed' | 'revoked' | 'badSignature' | 'other';
export interface FtpCertificateProblem {
  endpoint: FtpEndpoint;
  stage: 'control' | 'data';
  issues: FtpCertificateIssue[];
  observedSha256: string;
  previousSha256: string | null;
  certificate: { sha256: string; subject: string; issuer: string; notBefore: string; notAfter: string; san: string[] } | null;
}
export interface CertificateApproval {
  endpoint: FtpEndpoint;
  sha256: string;
  previousSha256: string | null;
}

export interface DriveRow {
  id: string;
  label: string;
  mountPoint: string;
  backend: string;
  state: DriveState;
  message: string | null;
  certificateError: FtpCertificateProblem | null;
  /** 업로드가 끝나지 않은 파일 전체 수 */
  pendingUploads: number;
  /** 그중 전송 중이거나 닫을 때 바로 반영할 파일 수 */
  uploading: number;
  /** 그중 마지막 시도가 실패한 파일 수 */
  failedUploads: number;
  activeDownloads: number;
  autoMount: boolean;
  readOnly: boolean;
  configured: boolean;
}

/** 백그라운드 업로드를 기다리는 파일 수 */
export const waitingUploads = (d: DriveRow) =>
  Math.max(0, d.pendingUploads - d.uploading - d.failedUploads);

/** through: 실시간 업로드(완료 표시와 원격 저장 일치), back: 백그라운드 업로드 */
export type WriteMode = 'through' | 'back';

export interface StatusView {
  locked: boolean;
  locking: boolean;
  pinConfigured: boolean;
  running: boolean;
  agentVersion: string | null;
  configError: string | null;
  drives: DriveRow[];
}

export interface MountResult {
  id: string;
  error: string | FtpCertificateProblem | null;
}

export interface CacheSettings {
  metadataTtlSecs: number;
  blockSizeMib: number;
  memoryLimitMib: number;
  pollIntervalSecs: number;
  diskLimitMib: number;
  readaheadBlocks: number;
}

export interface TransferSettings {
  uploadKibPerSec: number;
  downloadKibPerSec: number;
}

export interface SecretInfo {
  field: string;
  label: string;
  source: 'credential' | 'env' | 'none';
  reference: string | null;
  stored: boolean;
}

export interface DriveDetail {
  id: string;
  label: string;
  mountPoint: string;
  readOnly: boolean;
  autoMount: boolean;
  backend: BackendKind;
  connection: { label: string; value: string }[];
  connectionEdit: Record<string, string>;
  trustedFtpSha256: string | null;
  secrets: SecretInfo[];
  cache: CacheSettings;
  transfer: TransferSettings;
  writeMode: WriteMode;
  proxy: { url: string; username: string | null } | null;
}

export interface ProxyInput {
  url: string;
  username: string;
  password: string;
}

export type BackendInput =
  | { type: 'local'; root: string }
  | { type: 'webdav'; url: string; username: string; password: string; pinnedCertSha256: string }
  | {
      type: 'sftp';
      sshShell: boolean;
      useSshConfig: boolean;
      host: string;
      port: number;
      username: string;
      password: string;
      privateKey: string;
      keyPassphrase: string;
      root: string;
      knownHosts: string;
    }
  | {
      type: 's3';
      endpoint: string;
      region: string;
      bucket: string;
      prefix: string;
      accessKeyId: string;
      secretAccessKey: string;
      pathStyle: boolean;
    }
  | {
      type: 'ftp';
      host: string;
      port: number;
      username: string;
      password: string;
      tls: 'none' | 'explicit' | 'implicit';
      pinnedCertSha256?: string;
      encoding: string;
      root: string;
    }
  | {
      type: 'gdrive';
      clientId: string;
      clientSecret: string;
      /** googleSignIn이 돌려준 로그인 표식 */
      session: string;
      sharedDriveId: string;
      rootFolderId: string;
    };

export interface GoogleSignIn {
  session: string;
  account: string | null;
}

export interface NewDrive {
  id: string;
  label: string;
  mountPoint: string;
  readOnly: boolean;
  autoMount: boolean;
  proxy: ProxyInput | null;
  backend: BackendInput;
}

export interface DrivePatch {
  label: string;
  mountPoint: string;
  readOnly: boolean;
  autoMount: boolean;
  cache: CacheSettings;
  transfer: TransferSettings;
  writeMode: WriteMode;
  proxy: ProxyInput | null;
}

/** 트레이 알림 대분류별 표시 여부 */
export interface NotificationSettings {
  mountStatus: boolean;
  fileTransfers: boolean;
  lockRecovery: boolean;
  autoUpdater: boolean;
}

export interface SettingsView {
  lockOnSessionLock: boolean;
  idleLockMinutes: number;
  notifications: NotificationSettings;
  explorerMenu: boolean;
  autostart: boolean;
  autostartCommand: string | null;
  configPath: string;
  logDir: string;
  cliPath: string;
  cliFound: boolean;
  guiVersion: string;
  agentRunning: boolean;
  agentVersion: string | null;
}

/** Rust 쪽 오류 문자열을 Error로 바꿉니다. */
async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw new Error(errorText(e), { cause: e });
  }
}

export const api = {
  status: () => call<StatusView>('agent_status'),
  lock: () => call<void>('lock_drives'),
  unlock: (pin: string) => call<void>('unlock_drives', { pin }),
  setPin: (current: string, newPin: string) => call<void>('set_lock_pin', { current, new: newPin }),
  mount: (id: string) => call<void>('mount_drive', { id }),
  mountAll: () => call<MountResult[]>('mount_all'),
  unmount: (id: string) => call<void>('unmount_drive', { id }),
  drive: (id: string) => call<DriveDetail>('get_drive', { id }),
  addDrive: (drive: NewDrive, approval: CertificateApproval | null = null) => call<string>('add_drive', { drive, approval }),
  updateDrive: (id: string, patch: DrivePatch) => call<void>('update_drive', { id, patch }),
  updateConnection: (id: string, fields: Record<string, string>, approval: CertificateApproval | null = null) => call<string>('update_connection', { id, fields, approval }),
  updateFtpTrust: (id: string, approval: CertificateApproval | null) => call<void>('update_ftp_trust', { id, approval }),
  setSecret: (id: string, field: string, value: string) =>
    call<void>('set_drive_secret', { id, field, value }),
  deleteDrive: (id: string) => call<number>('delete_drive', { id }),
  testConnection: (backend: BackendInput, proxy: ProxyInput | null, approval: CertificateApproval | null = null) =>
    call<string>('test_connection', { backend, proxy, approval }),
  checkDrive: (id: string) => call<string>('check_drive', { id }),
  freeLetters: () => call<string[]>('free_drive_letters'),
  settings: () => call<SettingsView>('get_settings'),
  setExplorerMenu: (enabled: boolean) => call<SettingsView>('set_explorer_menu', { enabled }),
  launchDrive: () => call<string | null>('launch_drive'),
  setAutostart: (enabled: boolean) => call<SettingsView>('set_autostart', { enabled }),
  setAutoLock: (sessionLock: boolean, idleMinutes: number) => call<SettingsView>('set_auto_lock', { sessionLock, idleMinutes }),
  setNotifications: (notifications: NotificationSettings) =>
    call<SettingsView>('set_notifications', { notifications }),
  stopAgent: () => call<boolean>('stop_agent'),
  /** 내장 OAuth 클라이언트로 바로 로그인할 수 있는 빌드인지 확인합니다. */
  googleBuiltinClient: () => call<boolean>('google_builtin_client'),
  openPrivacyPolicy: () => call<void>('open_privacy_policy'),
  /** 기본 브라우저로 Google 로그인을 열고 끝날 때까지 기다립니다. */
  googleSignIn: (clientId: string, clientSecret: string, proxy: ProxyInput | null) =>
    call<GoogleSignIn>('google_sign_in', { clientId, clientSecret, proxy }),
  googleCancelSignIn: () => call<boolean>('google_cancel_sign_in'),
  googleReauthorize: (id: string) => call<string>('google_reauthorize', { id }),
};

export const BACKEND_LABEL: Record<string, string> = {
  local: '로컬 폴더',
  webdav: 'WebDAV',
  sftp: 'SSH / SFTP',
  s3: 'S3 호환',
  ftp: 'FTP',
  gdrive: 'Google Drive',
};

export const STATE_LABEL: Record<DriveState, string> = {
  mounted: '마운트됨',
  unmounted: '해제됨',
  failed: '실패',
};

export function errorText(e: unknown): string {
  if (ftpCertificateProblem(e)) return 'FTPS 서버 인증서를 확인하세요';
  return e instanceof Error ? e.message : String(e);
}

export function ftpCertificateProblem(e: unknown): FtpCertificateProblem | null {
  const value: unknown = e instanceof Error ? e.cause : e;
  if (typeof value !== 'object' || value === null || !('issues' in value) || !('endpoint' in value)) return null;
  return value as FtpCertificateProblem;
}
