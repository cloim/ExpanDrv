import { useRef, useState } from 'react';
import type { CertificateApproval, FtpCertificateIssue, FtpCertificateProblem } from '../api';
import { Modal } from '../components/Modal';

const LABELS: Record<FtpCertificateIssue, string> = {
  unknownIssuer: '신뢰할 수 없는 발급자',
  nameMismatch: '호스트명 또는 IP 주소 불일치',
  expired: '유효기간 만료',
  notValidYet: '유효기간 시작 전',
  changed: '저장된 인증서 변경',
  malformed: '읽을 수 없는 인증서',
  revoked: '폐기된 인증서',
  badSignature: 'TLS 서명 검증 실패',
  other: '추가 검증 오류',
};

const APPROVABLE = new Set<FtpCertificateIssue>(['unknownIssuer', 'nameMismatch', 'expired', 'notValidYet', 'changed']);
const displayFingerprint = (sha256: string) => sha256.match(/.{2}/g)?.join(':') ?? sha256;

export function FtpCertificateModal({ problem, busy = false, onClose, onApprove }: {
  problem: FtpCertificateProblem;
  busy?: boolean;
  onClose: () => void;
  onApprove: (approval: CertificateApproval) => void;
}) {
  const cancel = useRef<HTMLButtonElement>(null);
  const [copyStatus, setCopyStatus] = useState('');
  const { certificate, endpoint, issues, previousSha256, stage } = problem;
  const changed = issues.includes('changed');
  const canApprove = certificate && stage === 'control' && issues.length > 0 && issues.every((issue) => APPROVABLE.has(issue));
  const copy = async (value: string) => {
    try {
      await navigator.clipboard.writeText(displayFingerprint(value));
      setCopyStatus('SHA-256 지문을 복사했습니다');
    } catch {
      setCopyStatus('자동 복사에 실패했습니다. 지문을 선택해 복사하세요');
    }
  };
  const fingerprint = (label: string, value: string) => (
    <div className="min-w-0 rounded-lg border border-line p-3">
      <div className="mb-1 flex flex-wrap items-center justify-between gap-2">
        <span className="text-xs font-semibold">{label}</span>
        <button type="button" className="btn btn-ghost" onClick={() => void copy(value)}>복사</button>
      </div>
      <code className="break-all text-xs">{displayFingerprint(value)}</code>
    </div>
  );
  const host = endpoint.host.includes(':') ? '[' + endpoint.host + ']' : endpoint.host;

  return <Modal isOpen onClose={() => { if (!busy) onClose(); }} title={changed ? '서버 인증서 변경' : 'FTPS 서버 인증서 확인'}
    size="lg" initialFocusRef={cancel} closeOnEscape={!busy} closeOnOverlayClick={false}
    footer={<>
      <button ref={cancel} type="button" className="btn btn-ghost" disabled={busy} onClick={onClose}>{canApprove ? '취소' : '닫기'}</button>
      {canApprove ? <button type="button" className="btn btn-primary" disabled={busy}
        onClick={() => onApprove({ endpoint, sha256: certificate.sha256, previousSha256 })}>
        {busy ? '연결 확인 중' : changed ? '새 인증서로 교체하고 연결' : '이 인증서 신뢰하고 연결'}
      </button> : null}
    </>}>
    <div className="flex flex-col gap-4 break-keep">
      <p className="text-sm"><strong className="break-all">{host}:{endpoint.port}</strong>{' | '}
        {endpoint.tls === 'implicit' ? '암묵적 TLS' : '명시적 TLS'}{' | '}{stage === 'control' ? '제어 연결' : '데이터 연결'}
      </p>
      <ul className="flex flex-wrap gap-2" aria-label="인증서 검증 결과">
        {issues.map((issue) => <li key={issue} className="rounded-full border border-line px-2 py-1 text-xs text-danger">{LABELS[issue]}</li>)}
      </ul>
      <div className="text-sm leading-relaxed text-ink-2">
        {changed ? <p>정상 인증서 갱신 또는 중간자 공격으로 지문이 달라질 수 있습니다.</p> : null}
        {canApprove ? <p>별도 연락 수단으로 서버 관리자에게 지문을 확인한 뒤 승인하세요.</p> : <p>서버 설정과 인증서를 확인한 뒤 다시 연결하세요.</p>}
        {issues.includes('unknownIssuer') ? <p>발급자를 신뢰할 수 없어 인증서의 폐기 상태를 확인할 수 없습니다.</p> : null}
      </div>
      {certificate ? (
        <dl className="grid grid-cols-[max-content_minmax(0,1fr)] gap-x-4 gap-y-2 text-sm">
          <dt>주체</dt><dd className="break-all">{certificate.subject || '없음'}</dd>
          <dt>발급자</dt><dd className="break-all">{certificate.issuer || '없음'}</dd>
          <dt>유효기간</dt><dd className="break-all">{certificate.notBefore} ~ {certificate.notAfter}</dd>
          <dt>SAN</dt><dd className="break-all">{certificate.san.join(', ') || '없음'}</dd>
        </dl>
      ) : null}
      <div className={previousSha256 ? 'grid grid-cols-1 gap-2 sm:grid-cols-2' : ''}>
        {previousSha256 ? fingerprint('이전 SHA-256 지문', previousSha256) : null}
        {fingerprint(previousSha256 ? '새 SHA-256 지문' : 'SHA-256 지문', problem.observedSha256)}
      </div>
      <p className="min-h-4 text-xs text-ink-2" role="status">{copyStatus}</p>
    </div>
  </Modal>;
}
