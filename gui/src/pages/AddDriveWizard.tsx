import { useEffect, useRef, useState } from 'react';
import type { ChangeEvent, ReactNode } from 'react';
import { useNavigate } from 'react-router-dom';
import { CircleAlert, CircleCheck, Cloud, Folder, HardDrive, Loader2, PlugZap, Server, Database, Network } from 'lucide-react';
import type { LucideIcon } from 'lucide-react';
import { Modal } from '../components/Modal';
import { FtpCertificateModal } from '../ui/FtpCertificateModal';
import { ftpCertificateProblem } from '../api';
import type { CertificateApproval, FtpCertificateProblem } from '../api';
import SelectControl from '../components/SelectControl';
import { api, errorText } from '../api';
import type { BackendInput, BackendKind, NewDrive, ProxyInput } from '../api';
import { useStatus } from '../status';
import { Field, Skeleton, Switch } from '../ui/controls';
import { useToast } from '../ui/Toast';
import { recoveryAdvice } from '../recovery';
import { GoogleSignInButton } from '../ui/GoogleSignInButton';

const KINDS: { kind: BackendKind; title: string; desc: string; icon: LucideIcon }[] = [
  { kind: 'webdav', title: 'WebDAV', desc: 'Nextcloud, NAS 등 HTTPS 파일 서버', icon: Cloud },
  { kind: 'sftp', title: 'SSH / SFTP', desc: 'SSH 셸 또는 SFTP로 서버 폴더 연결', icon: Server },
  { kind: 's3', title: 'S3 호환', desc: '버킷과 접두사 단위 객체 저장소', icon: Database },
  { kind: 'ftp', title: 'FTP, FTPS', desc: '명시적, 암묵적 TLS 지원', icon: Network },
  { kind: 'gdrive', title: 'Google Drive', desc: '내 드라이브, 공유 드라이브. 브라우저로 로그인', icon: HardDrive },
  { kind: 'local', title: '로컬 폴더', desc: '테스트와 검증용', icon: Folder },
];

const STEPS = ['저장소 종류', '연결 정보', '드라이브'];

const ENCODINGS = ['utf-8', 'euc-kr', 'shift_jis', 'gbk', 'big5', 'iso-8859-1', 'windows-1252'];

type Form = Record<string, string>;

const DEFAULTS: Form = {
  root: '',
  url: '',
  username: '',
  password: '',
  pinnedCertSha256: '',
  host: '',
  port: '',
  privateKey: '',
  keyPassphrase: '',
  remoteRoot: '/',
  knownHosts: '',
  useSshConfig: 'false',
  sshShell: 'false',
  endpoint: '',
  region: 'us-east-1',
  bucket: '',
  prefix: '',
  accessKeyId: '',
  secretAccessKey: '',
  tls: 'explicit',
  encoding: 'utf-8',
  customClient: 'false',
  clientId: '',
  clientSecret: '',
  sharedDriveId: '',
  rootFolderId: '',
};

/** Google 로그인 진행 상태. 갱신 토큰은 Rust 쪽에 두고 화면은 표식만 받습니다. */
type GoogleState = { phase: 'idle' | 'running' | 'ok' | 'fail'; session: string; account: string | null; message: string };
const GOOGLE_IDLE: GoogleState = { phase: 'idle', session: '', account: null, message: '' };
const DRIVE_ITEM_ID = /^[A-Za-z0-9_-]*$/;

const DEFAULT_PORT: Partial<Record<BackendKind, string>> = { sftp: '22', ftp: '21' };

/** 단계별 필수 입력 확인. 최종 검증은 Rust 쪽에서 다시 합니다. */
function validateConnection(kind: BackendKind, f: Form, proxyOn: boolean, proxy: ProxyInput, signedIn = false): Record<string, string> {
  const e: Record<string, string> = {};
  const need = (key: string, msg: string) => {
    if (!f[key]?.trim()) e[key] = msg;
  };
  const port = () => {
    const n = Number(f.port);
    if (!Number.isInteger(n) || n < 1 || n > 65535) e.port = '1~65535 사이 숫자를 입력하세요';
  };
  switch (kind) {
    case 'local':
      need('root', '폴더 경로를 입력하세요');
      break;
    case 'webdav':
      need('url', 'URL을 입력하세요');
      if (f.url && !/^https?:\/\//i.test(f.url.trim())) e.url = 'https:// 또는 http://로 시작해야 합니다';
      break;
    case 'sftp':
      need('host', '호스트를 입력하세요');
      if (f.useSshConfig !== 'true') {
        need('username', '사용자를 입력하세요');
        port();
        if (!f.password && !f.privateKey.trim()) e.password = '암호나 개인키 중 하나가 필요합니다';
      }
      break;
    case 's3':
      need('endpoint', '엔드포인트를 입력하세요');
      need('bucket', '버킷을 입력하세요');
      need('region', '리전을 입력하세요');
      need('accessKeyId', '액세스 키 ID를 입력하세요');
      need('secretAccessKey', '비밀 액세스 키를 입력하세요');
      if (f.endpoint && !/^https?:\/\//i.test(f.endpoint.trim()))
        e.endpoint = 'https:// 또는 http://로 시작해야 합니다';
      break;
    case 'ftp':
      need('host', '호스트를 입력하세요');
      need('username', '사용자를 입력하세요');
      port();
      break;
    case 'gdrive':
      if (f.customClient === 'true') {
        need('clientId', 'OAuth 클라이언트 ID를 입력하세요');
        need('clientSecret', '클라이언트 보안 비밀을 입력하세요');
      }
      if (!DRIVE_ITEM_ID.test(f.sharedDriveId.trim())) e.sharedDriveId = '영문, 숫자, -, _만 쓸 수 있습니다';
      if (!DRIVE_ITEM_ID.test(f.rootFolderId.trim())) e.rootFolderId = '영문, 숫자, -, _만 쓸 수 있습니다';
      if (!signedIn) e.signIn = 'Google 계정으로 로그인하세요';
      break;
  }
  if (proxyOn && kind !== 'local') {
    if (!/^(socks5h?|http):\/\/[^/@\s]+:\d+\/?$/i.test(proxy.url.trim()))
      e.proxyUrl = 'socks5://, socks5h:// 또는 http://호스트:포트 형식이어야 합니다';
  }
  return e;
}

/** 비어 있는 ID는 앱에 내장된 클라이언트를 뜻합니다. */
function googleClient(f: Form): { clientId: string; clientSecret: string } {
  return f.customClient === 'true'
    ? { clientId: f.clientId.trim(), clientSecret: f.clientSecret }
    : { clientId: '', clientSecret: '' };
}

function toBackend(kind: BackendKind, f: Form, googleSession = ''): BackendInput {
  switch (kind) {
    case 'local':
      return { type: 'local', root: f.root };
    case 'webdav':
      return {
        type: 'webdav',
        url: f.url,
        username: f.username,
        password: f.password,
        pinnedCertSha256: f.pinnedCertSha256,
      };
    case 'sftp':
      return {
        type: 'sftp',
        sshShell: f.sshShell === 'true',
        useSshConfig: f.useSshConfig === 'true',
        host: f.host,
        port: f.useSshConfig === 'true' ? 22 : Number(f.port),
        username: f.useSshConfig === 'true' ? '' : f.username,
        password: f.password,
        privateKey: f.useSshConfig === 'true' ? '' : f.privateKey,
        keyPassphrase: f.keyPassphrase,
        root: f.remoteRoot,
        knownHosts: f.useSshConfig === 'true' ? '' : f.knownHosts,
      };
    case 's3':
      return {
        type: 's3',
        endpoint: f.endpoint,
        region: f.region,
        bucket: f.bucket,
        prefix: f.prefix,
        accessKeyId: f.accessKeyId,
        secretAccessKey: f.secretAccessKey,
        pathStyle: f.pathStyle !== 'false',
      };
    case 'ftp':
      return {
        type: 'ftp',
        host: f.host,
        port: Number(f.port),
        username: f.username,
        password: f.password,
        tls: f.tls as 'none' | 'explicit' | 'implicit',
        pinnedCertSha256: f.tls === 'none' ? '' : f.pinnedCertSha256,
        encoding: f.encoding,
        root: f.remoteRoot,
      };
    case 'gdrive':
      return {
        type: 'gdrive',
        ...googleClient(f),
        session: googleSession,
        sharedDriveId: f.sharedDriveId.trim(),
        rootFolderId: f.rootFolderId.trim(),
      };
  }
}

type TestState = { phase: 'idle' | 'running' | 'ok' | 'fail'; message: string };

export function AddDriveWizard() {
  const navigate = useNavigate();
  const toast = useToast();
  const { refresh } = useStatus();
  const close = () => navigate('/drives');

  const [step, setStep] = useState(0);
  const [kind, setKind] = useState<BackendKind>('webdav');
  const [form, setForm] = useState<Form>({ ...DEFAULTS });
  const [proxyOn, setProxyOn] = useState(false);
  const [proxy, setProxy] = useState<ProxyInput>({ url: '', username: '', password: '' });
  const [id, setId] = useState('');
  const [label, setLabel] = useState('');
  const [letters, setLetters] = useState<string[] | null>(null);
  const [mountSel, setMountSel] = useState('');
  const [folder, setFolder] = useState('');
  const [readOnly, setReadOnly] = useState(false);
  const [autoMount, setAutoMount] = useState(true);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [test, setTest] = useState<TestState>({ phase: 'idle', message: '' });
  const [certificateProblem, setCertificateProblem] = useState<FtpCertificateProblem | null>(null);
  const [approvedCert, setApprovedCert] = useState<CertificateApproval | null>(null);
  const connectionRevision = useRef(0);
  const [saving, setSaving] = useState(false);
  const [google, setGoogle] = useState<GoogleState>(GOOGLE_IDLE);
  const [builtinClient, setBuiltinClient] = useState(false);
  const firstField = useRef<HTMLInputElement>(null);
  const kindField = useRef<HTMLInputElement>(null);

  useEffect(() => {
    api
      .freeLetters()
      .then((ls) => {
        setLetters(ls);
        setMountSel((cur) => cur || ls[0] || 'folder');
      })
      .catch(() => {
        setLetters([]);
        setMountSel('folder');
      });
  }, []);

  useEffect(() => {
    if (step > 0) window.setTimeout(() => firstField.current?.focus(), 0);
  }, [step]);

  // 내장 클라이언트가 없는 빌드(직접 빌드한 경우)에서는 클라이언트를 입력받습니다.
  useEffect(() => {
    api
      .googleBuiltinClient()
      .catch(() => false)
      .then((ok) => {
        setBuiltinClient(ok);
        if (!ok) setForm((f) => ({ ...f, customClient: 'true' }));
      });
  }, []);

  // 창을 닫으면 브라우저 로그인 대기도 멈춥니다.
  useEffect(() => () => void api.googleCancelSignIn().catch(() => false), []);

  const signedIn = google.phase === 'ok' && google.session !== '';

  const set = (key: string) => (e: ChangeEvent<HTMLInputElement | HTMLSelectElement>) => {
    const value = e.target.value;
    connectionRevision.current += 1;
    if (['host', 'port', 'tls', 'pinnedCertSha256'].includes(key)) setApprovedCert(null);
    setCertificateProblem(null);
    setForm((f) => {
      const next = { ...f, [key]: value };
      // 암묵적 TLS로 바꾸면 기본 포트도 990으로 맞춥니다.
      if (key === 'tls' && kind === 'ftp' && (f.port === '21' || f.port === '990'))
        next.port = value === 'implicit' ? '990' : '21';
      return next;
    });
    setErrors(({ [key]: _, ...rest }) => rest);
    setTest({ phase: 'idle', message: '' });
    // 로그인은 OAuth 클라이언트에 묶이므로 클라이언트를 바꾸면 다시 로그인합니다.
    if (key === 'clientId' || key === 'clientSecret') resetGoogle();
  };

  const resetGoogle = () => {
    if (google.phase === 'running') void api.googleCancelSignIn().catch(() => false);
    setGoogle(GOOGLE_IDLE);
  };

  const chooseKind = (k: BackendKind) => {
    connectionRevision.current += 1;
    setApprovedCert(null);
    setCertificateProblem(null);
    setKind(k);
    setForm((f) => ({ ...f, port: DEFAULT_PORT[k] ?? '', username: k === 'ftp' && !f.username ? 'anonymous' : f.username }));
    setTest({ phase: 'idle', message: '' });
    setErrors({});
  };

  const proxyInput = (): ProxyInput | null => (proxyOn && kind !== 'local' ? proxy : null);

  const proxyChanged = () => {
    connectionRevision.current += 1;
    setApprovedCert(null);
    setCertificateProblem(null);
    setTest({ phase: 'idle', message: '' });
  };

  const signIn = async () => {
    if (google.phase === 'running') {
      await api.googleCancelSignIn().catch(() => false);
      return;
    }
    const e = validateConnection(kind, form, proxyOn, proxy, true);
    setErrors(e);
    if (Object.keys(e).length) return;
    const { clientId, clientSecret } = googleClient(form);
    setGoogle({ ...GOOGLE_IDLE, phase: 'running' });
    setTest({ phase: 'idle', message: '' });
    try {
      const r = await api.googleSignIn(clientId, clientSecret, proxyInput());
      setGoogle({ phase: 'ok', session: r.session, account: r.account, message: '' });
    } catch (err) {
      setGoogle({ ...GOOGLE_IDLE, phase: 'fail', message: errorText(err) });
    }
  };

  const runTest = async (approval = approvedCert) => {
    const e = validateConnection(kind, form, proxyOn, proxy, signedIn);
    setErrors(e);
    if (Object.keys(e).length) return;
    setTest({ phase: 'running', message: '' });
    const revision = connectionRevision.current;
    try {
      const message = await api.testConnection(toBackend(kind, form, google.session), proxyInput(), approval);
      if (revision !== connectionRevision.current) return;
      setApprovedCert(approval);
      setCertificateProblem(null);
      setTest({ phase: 'ok', message });
    } catch (err) {
      if (revision !== connectionRevision.current) return;
      setApprovedCert(null);
      setCertificateProblem(ftpCertificateProblem(err));
      setTest({ phase: 'fail', message: errorText(err) });
    }
  };

  const validateDrive = () => {
    const e: Record<string, string> = {};
    if (!/^[A-Za-z0-9_-]{1,32}$/.test(id)) e.id = '영문, 숫자, -, _로 1~32자';
    if ([...(label || id)].length > 32) e.label = '32자 이하로 입력하세요';
    if (mountSel === 'folder' && !/^[A-Za-z]:\\/.test(folder.trim())) e.folder = 'C:\\Mounts\\nas 같은 절대 경로를 입력하세요';
    if (!mountSel) e.mount = '마운트 지점을 고르세요';
    return e;
  };

  const next = () => {
    if (step === 1) {
      const e = validateConnection(kind, form, proxyOn, proxy, signedIn);
      setErrors(e);
      if (Object.keys(e).length) return;
    }
    setStep((s) => s + 1);
  };

  const save = async () => {
    const e = validateDrive();
    setErrors(e);
    if (Object.keys(e).length) return;
    const drive: NewDrive = {
      id,
      label: label.trim() || id,
      mountPoint: mountSel === 'folder' ? folder.trim() : mountSel,
      readOnly,
      autoMount,
      proxy: proxyInput(),
      backend: toBackend(kind, form, google.session),
    };
    setSaving(true);
    try {
      await api.addDrive(drive, approvedCert);
      toast.ok(`${id} 드라이브를 추가했습니다`);
      void refresh();
      close();
    } catch (err) {
      setCertificateProblem(ftpCertificateProblem(err));
      toast.error(`저장하지 못했습니다: ${errorText(err)}`);
      setSaving(false);
    }
  };

  const input = (key: string, labelText: string, opts: { type?: string; placeholder?: string; hint?: string; mono?: boolean; first?: boolean } = {}) => (
    <Field label={labelText} error={errors[key]} hint={opts.hint}>
      {(p) => (
        <input
          {...p}
          ref={opts.first ? firstField : undefined}
          className={`control ${opts.mono ? 'mono' : ''}`}
          type={opts.type ?? 'text'}
          value={form[key] ?? ''}
          placeholder={opts.placeholder}
          autoComplete={opts.type === 'password' ? 'new-password' : 'off'}
          spellCheck={false}
          onChange={set(key)}
        />
      )}
    </Field>
  );

  const connectionFields: Record<BackendKind, ReactNode> = {
    local: input('root', '폴더 경로', { placeholder: 'C:\\Data\\share', mono: true, first: true }),
    webdav: (
      <>
        {input('url', 'URL', { placeholder: 'https://dav.example.com/remote.php/dav/files/me/', mono: true, first: true })}
        <div className="grid grid-cols-2 gap-4">
          {input('username', '사용자', { hint: '선택' })}
          {input('password', '암호', { type: 'password', hint: '선택' })}
        </div>
        {input('pinnedCertSha256', '인증서 SHA-256 지문', { hint: '자체 서명 인증서일 때만', mono: true })}
      </>
    ),
    sftp: (
      <>
        <Field label="연결 방식" hint={form.sshShell === 'true' ? '서버의 Python 3로 파일을 처리합니다. SFTP 서비스 활성화 없이 SSH 셸 권한으로 연결합니다' : undefined}>
          {(p) => <SelectControl {...p} value={form.sshShell} onChange={set('sshShell')}>
            <option value="false">SFTP</option>
            <option value="true">SSH 셸</option>
          </SelectControl>}
        </Field>
        <Switch label="로컬 SSH 설정 사용" hint="ssh sfa3처럼 별칭만 입력합니다. 주소·사용자·포트·개인키를 로컬 SSH 설정에서 가져옵니다"
          checked={form.useSshConfig === 'true'} onChange={(v) => {
            setForm((f) => ({ ...f, useSshConfig: String(v) }));
            setErrors({});
            setTest({ phase: 'idle', message: '' });
          }} />
        {form.useSshConfig === 'true' ? <>
          {input('host', 'SSH 호스트 또는 별칭', { placeholder: 'sfa3', first: true })}
          <div className="grid grid-cols-2 gap-4">
            {input('password', '암호', { type: 'password', hint: '키 인증이면 비움' })}
            {input('keyPassphrase', '개인키 암호문', { type: 'password', hint: '선택' })}
          </div>
          {input('remoteRoot', '원격 루트', { mono: true })}
          <p className="text-xs leading-relaxed text-ink-3">디스크에 저장된 개인키와 known_hosts를 사용합니다. ssh-agent, ProxyJump, ProxyCommand는 아직 지원하지 않습니다</p>
        </> : <>
        <div className="grid grid-cols-[1fr_110px] gap-4">
          {input('host', '호스트', { placeholder: 'sftp.example.com', first: true })}
          {input('port', '포트', { type: 'number' })}
        </div>
        <div className="grid grid-cols-2 gap-4">
          {input('username', '사용자')}
          {input('password', '암호', { type: 'password', hint: '개인키를 쓰면 선택' })}
        </div>
        <div className="grid grid-cols-2 gap-4">
          {input('privateKey', '개인키 파일', { placeholder: 'C:\\Users\\me\\.ssh\\id_ed25519', mono: true, hint: '선택' })}
          {input('keyPassphrase', '개인키 암호문', { type: 'password', hint: '선택' })}
        </div>
        <div className="grid grid-cols-2 gap-4">
          {input('remoteRoot', '원격 루트', { mono: true })}
          {input('knownHosts', 'known_hosts 파일', { hint: '비우면 기본 위치', mono: true })}
        </div>
        </>}
      </>
    ),
    s3: (
      <>
        {input('endpoint', '엔드포인트', { placeholder: 'https://s3.example.com', mono: true, first: true })}
        <div className="grid grid-cols-2 gap-4">
          {input('bucket', '버킷')}
          {input('region', '리전')}
        </div>
        {input('prefix', '접두사', { hint: '비우면 버킷 루트', placeholder: 'photos/', mono: true })}
        <div className="grid grid-cols-2 gap-4">
          {input('accessKeyId', '액세스 키 ID', { mono: true })}
          {input('secretAccessKey', '비밀 액세스 키', { type: 'password' })}
        </div>
        <Switch
          label="경로 방식 주소"
          hint="MinIO 등 호환 서버는 대개 켜고, 끄면 가상 호스트 방식을 씁니다"
          checked={form.pathStyle !== 'false'}
          onChange={(v) => setForm((f) => ({ ...f, pathStyle: v ? 'true' : 'false' }))}
        />
      </>
    ),
    ftp: (
      <>
        <div className="grid grid-cols-[1fr_110px] gap-4">
          {input('host', '호스트', { placeholder: 'ftp.example.com', first: true })}
          {input('port', '포트', { type: 'number' })}
        </div>
        <div className="grid grid-cols-2 gap-4">
          {input('username', '사용자')}
          {input('password', '암호', { type: 'password', hint: '익명이면 비움' })}
        </div>
        <div className="grid grid-cols-3 gap-4">
          <Field label="TLS">
            {(p) => (
              <SelectControl {...p} value={form.tls} onChange={set('tls')}>
                <option value="explicit">명시적(AUTH TLS)</option>
                <option value="implicit">암묵적(990)</option>
                <option value="none">사용 안 함</option>
              </SelectControl>
            )}
          </Field>
          <Field label="문자셋">
            {(p) => (
              <SelectControl {...p} value={form.encoding} onChange={set('encoding')}>
                {ENCODINGS.map((e) => (
                  <option key={e} value={e}>
                    {e}
                  </option>
                ))}
              </SelectControl>
            )}
          </Field>
          {input('remoteRoot', '원격 루트', { mono: true })}
        </div>
        {form.tls !== 'none' ? <details className="rounded-lg border border-line p-3">
          <summary className="cursor-pointer text-sm font-semibold">고급 설정{approvedCert ? ' | 인증서 확인됨' : form.pinnedCertSha256 ? ' | 수동 지문 설정됨' : ''}</summary>
          <div className="mt-3 flex flex-col gap-2">
            {input('pinnedCertSha256', '인증서 SHA-256 지문', { hint: '수동으로 인증서를 고정할 때 사용합니다', mono: true })}
            {approvedCert ? <>
              <code className="break-all text-xs">{approvedCert.sha256}</code>
              <button type="button" className="btn btn-ghost self-start" onClick={() => { setApprovedCert(null); setTest({ phase: 'idle', message: '' }); }}>인증서 신뢰 해제</button>
            </> : null}
          </div>
        </details> : null}
      </>
    ),
    gdrive: (
      <>
        {builtinClient ? (
          <Switch
            label="직접 만든 OAuth 클라이언트 사용"
            hint="회사 정책 등으로 별도 Google Cloud 프로젝트를 써야 할 때만 켭니다"
            checked={form.customClient === 'true'}
            onChange={(v) => {
              setForm((f) => ({ ...f, customClient: String(v) }));
              setErrors({});
              setTest({ phase: 'idle', message: '' });
              resetGoogle();
            }}
          />
        ) : null}
        {form.customClient === 'true' ? (
          <>
            <div className="grid grid-cols-2 gap-4">
              {input('clientId', 'OAuth 클라이언트 ID', { placeholder: '1234-abc.apps.googleusercontent.com', mono: true, first: true })}
              {input('clientSecret', '클라이언트 보안 비밀', { type: 'password' })}
            </div>
            <p className="break-keep text-xs leading-relaxed text-ink-3">
              Google Cloud 콘솔에서 Google Drive API를 사용 설정하고 데스크톱 앱 유형의 OAuth 클라이언트를 만드세요
            </p>
          </>
        ) : null}
        <div className="flex min-h-[44px] items-start gap-3 rounded-xl border border-line p-3">
          {google.phase === 'running' ? (
            <button type="button" className="btn btn-ghost flex-none" onClick={() => void signIn()}>
              <Loader2 size={16} className="spin" aria-hidden="true" />
              로그인 취소
            </button>
          ) : (
            <GoogleSignInButton onClick={() => void signIn()}>
              {signedIn ? '다른 Google 계정으로 로그인' : 'Google 계정으로 로그인'}
            </GoogleSignInButton>
          )}
          <p className="min-w-0 self-center text-[13px]" role="status" aria-live="polite">
            {google.phase === 'running' ? (
              <span className="text-ink-2">브라우저에서 로그인하고 Drive 접근을 허용하세요</span>
            ) : signedIn ? (
              <span className="inline-flex items-center gap-1.5 font-semibold text-ok">
                <CircleCheck size={16} aria-hidden="true" />
                {google.account ? `${google.account} 계정으로 로그인했습니다` : '로그인했습니다'}
              </span>
            ) : google.phase === 'fail' ? (
              <span className="inline-flex items-start gap-1.5 break-all text-danger">
                <CircleAlert size={16} className="mt-0.5 flex-none" aria-hidden="true" />
                {google.message}
              </span>
            ) : errors.signIn ? (
              <span className="text-danger">{errors.signIn}</span>
            ) : (
              <span className="text-ink-3">기본 브라우저에서 Google 로그인 창이 열립니다</span>
            )}
          </p>
        </div>
        <p className="break-keep text-xs leading-relaxed text-ink-2">
          ExpanDrv는 로그인한 계정의 Drive 파일을 이 PC의 드라이브로 표시하고, 직접 열거나 바꾼 내용을 읽고 쓰는 데만 사용합니다. 파일과 로그인
          정보는 개발자 서버로 보내지 않습니다.{' '}
          <button
            type="button"
            className="cursor-pointer font-semibold text-accent-ink underline underline-offset-2"
            onClick={() => void api.openPrivacyPolicy().catch((e) => toast.error(errorText(e)))}
          >
            개인정보처리방침
          </button>
        </p>
        <div className="grid grid-cols-2 gap-4">
          {input('sharedDriveId', '공유 드라이브 ID', { hint: '비우면 내 드라이브', mono: true })}
          {input('rootFolderId', '루트 폴더 ID', { hint: '선택, 폴더 주소의 마지막 부분', mono: true })}
        </div>
      </>
    ),
  };

  const footer = (
    <div className="flex w-full items-center justify-between gap-3">
      <span className="text-xs text-ink-3">
        {step + 1} / {STEPS.length} 단계
      </span>
      <div className="flex gap-2">
        <button type="button" className="btn btn-ghost" onClick={step === 0 ? close : () => setStep((s) => s - 1)}>
          {step === 0 ? '취소' : '이전'}
        </button>
        {step < STEPS.length - 1 ? (
          <button type="button" className="btn btn-primary" onClick={next}>
            다음
          </button>
        ) : (
          <button type="button" className="btn btn-primary" disabled={saving} onClick={() => void save()}>
            {saving ? <Loader2 size={16} className="spin" aria-hidden="true" /> : null}
            저장
          </button>
        )}
      </div>
    </div>
  );

  return (
    <><Modal
      isOpen
      onClose={close}
      title="드라이브 추가"
      size="lg"
      resizable
      storageKey="add-drive"
      initialFocusRef={kindField}
      footer={footer}
    >
      <ol className="mb-5 flex items-center gap-2" aria-label="진행 단계">
        {STEPS.map((s, i) => (
          <li key={s} className="flex flex-1 items-center gap-2" aria-current={i === step ? 'step' : undefined}>
            <span
              className={`kbd-mono grid size-6 flex-none place-items-center rounded-full text-[11px] font-bold ${
                i < step ? 'bg-ok text-white' : i === step ? 'bg-accent text-white' : 'bg-surface-2 text-ink-3'
              }`}
            >
              {i + 1}
            </span>
            <span className={`text-[13px] font-semibold ${i === step ? 'text-ink' : 'text-ink-3'}`}>{s}</span>
            {i < STEPS.length - 1 ? <span className="h-px flex-1 bg-line" aria-hidden="true" /> : null}
          </li>
        ))}
      </ol>

      {step === 0 ? (
        <div role="radiogroup" aria-label="저장소 종류" className="grid grid-cols-2 gap-3">
          {KINDS.map(({ kind: k, title, desc, icon: Icon }) => (
            <label
              key={k}
              className={`flex cursor-pointer items-center gap-3 rounded-xl border p-4 transition-colors has-[:focus-visible]:ring-2 has-[:focus-visible]:ring-[var(--focus-ring)] ${
                kind === k ? 'border-accent bg-accent-soft' : 'border-line hover:bg-surface-2'
              }`}
            >
              <input
                type="radio"
                name="backend-kind"
                ref={kind === k ? kindField : undefined}
                className="sr-only"
                checked={kind === k}
                onChange={() => chooseKind(k)}
              />
              <span
                className={`grid size-10 flex-none place-items-center rounded-lg ${
                  kind === k ? 'bg-accent text-white' : 'bg-surface-2 text-ink-2'
                }`}
              >
                <Icon size={20} aria-hidden="true" />
              </span>
              <span className="min-w-0">
                <span className="block text-sm font-bold text-ink">{title}</span>
                <span className="block text-xs text-ink-3">{desc}</span>
              </span>
            </label>
          ))}
        </div>
      ) : null}

      {step === 1 ? (
        <div className="flex flex-col gap-4">
          {connectionFields[kind]}
          {kind !== 'local' ? (
            <div className="rounded-xl border border-line p-4">
              <Switch
                label="프록시 사용"
                hint="SOCKS5(socks5h) 또는 HTTP CONNECT"
                checked={proxyOn}
                onChange={(v) => {
                  setProxyOn(v);
                  proxyChanged();
                }}
              />
              {proxyOn ? (
                <div className="mt-3 grid grid-cols-3 gap-4">
                  <Field label="프록시 URL" error={errors.proxyUrl}>
                    {(p) => (
                      <input
                        {...p}
                        className="control mono"
                        value={proxy.url}
                        placeholder="socks5h://proxy.example.com:1080"
                        spellCheck={false}
                        onChange={(e) => {
                          setProxy((x) => ({ ...x, url: e.target.value }));
                          setErrors(({ proxyUrl: _, ...rest }) => rest);
                          proxyChanged();
                        }}
                      />
                    )}
                  </Field>
                  <Field label="사용자" hint="선택">
                    {(p) => (
                      <input
                        {...p}
                        className="control"
                        value={proxy.username}
                        autoComplete="off"
                        onChange={(e) => { setProxy((x) => ({ ...x, username: e.target.value })); proxyChanged(); }}
                      />
                    )}
                  </Field>
                  <Field label="암호" hint="선택">
                    {(p) => (
                      <input
                        {...p}
                        className="control"
                        type="password"
                        autoComplete="new-password"
                        value={proxy.password}
                        onChange={(e) => { setProxy((x) => ({ ...x, password: e.target.value })); proxyChanged(); }}
                      />
                    )}
                  </Field>
                </div>
              ) : null}
            </div>
          ) : null}

          <div className="flex min-h-[44px] items-start gap-3 rounded-xl bg-surface-2 p-3">
            <button
              type="button"
              className="btn btn-ghost flex-none"
              disabled={test.phase === 'running'}
              onClick={() => void runTest()}
            >
              {test.phase === 'running' ? (
                <Loader2 size={16} className="spin" aria-hidden="true" />
              ) : (
                <PlugZap size={16} aria-hidden="true" />
              )}
              연결 확인
            </button>
            <p className="min-w-0 self-center text-[13px]" role="status" aria-live="polite">
              {test.phase === 'idle' ? (
                <span className="text-ink-3">저장하기 전에 접속과 루트 목록 조회를 확인합니다</span>
              ) : test.phase === 'running' ? (
                <span className="text-ink-2">연결하는 중입니다</span>
              ) : test.phase === 'ok' ? (
                <span className="inline-flex items-center gap-1.5 font-semibold text-ok">
                  <CircleCheck size={16} aria-hidden="true" />
                  {test.message}
                </span>
              ) : (
                <span className="inline-flex items-start gap-1.5 break-all text-danger">
                  <CircleAlert size={16} className="mt-0.5 flex-none" aria-hidden="true" />
                  <span>{/UnknownIssuer/i.test(test.message) ? <span className="mb-1 block break-keep">{recoveryAdvice(test.message).text}</span> : null}{test.message}</span>
                </span>
              )}
            </p>
          </div>
        </div>
      ) : null}

      {step === 2 ? (
        <div className="flex flex-col gap-4">
          <div className="grid grid-cols-2 gap-4">
            <Field label="드라이브 ID" hint="영문, 숫자, -, _" error={errors.id}>
              {(p) => (
                <input
                  {...p}
                  ref={firstField}
                  className="control mono"
                  value={id}
                  placeholder="nas"
                  maxLength={32}
                  spellCheck={false}
                  onChange={(e) => {
                    setId(e.target.value);
                    setErrors(({ id: _, ...rest }) => rest);
                  }}
                />
              )}
            </Field>
            <Field label="레이블" hint="탐색기에 보일 이름" error={errors.label}>
              {(p) => (
                <input
                  {...p}
                  className="control"
                  value={label}
                  placeholder={id || 'NAS'}
                  maxLength={32}
                  onChange={(e) => setLabel(e.target.value)}
                />
              )}
            </Field>
          </div>
          <div className="grid grid-cols-2 gap-4">
            <Field label="마운트 지점" error={errors.mount}>
              {(p) =>
                letters === null ? (
                  <div className="flex h-9 items-center rounded-lg border border-line px-3">
                    <Skeleton className="w-20" />
                  </div>
                ) : (
                  <SelectControl {...p} value={mountSel} onChange={(e) => setMountSel(e.target.value)}>
                    {letters.map((l) => (
                      <option key={l} value={l}>
                        {l} 드라이브
                      </option>
                    ))}
                    <option value="folder">빈 폴더 경로에 연결</option>
                  </SelectControl>
                )
              }
            </Field>
            {mountSel === 'folder' ? (
              <Field label="폴더 경로" hint="없는 폴더" error={errors.folder}>
                {(p) => (
                  <input
                    {...p}
                    className="control mono"
                    value={folder}
                    placeholder="C:\Mounts\nas"
                    onChange={(e) => {
                      setFolder(e.target.value);
                      setErrors(({ folder: _, ...rest }) => rest);
                    }}
                  />
                )}
              </Field>
            ) : null}
          </div>
          <div className="flex flex-col gap-2 rounded-xl border border-line p-4">
            <Switch label="자동 마운트" hint="에이전트가 시작할 때 함께 마운트합니다" checked={autoMount} onChange={setAutoMount} />
            <Switch label="읽기 전용" hint="원격 파일을 바꾸지 않습니다" checked={readOnly} onChange={setReadOnly} />
          </div>
          <p className="text-xs leading-relaxed text-ink-3">
            비밀 값은 설정 파일에 쓰지 않고 Windows 자격 증명 관리자에 현재 사용자 전용으로 저장합니다
          </p>
        </div>
      ) : null}
    </Modal>
    {certificateProblem ? <FtpCertificateModal problem={certificateProblem} busy={test.phase === 'running' || saving}
      onClose={() => setCertificateProblem(null)} onApprove={(approval) => void runTest(approval)} /> : null}
    </>
  );
}
