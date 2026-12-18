//! Windows SSL 정책의 단일 오류와 별개로 체인 오류 비트 전체를 가져옵니다.
use expandrv_core::ftps::FtpCertificateIssue as Issue;
use rustls::pki_types::CertificateDer;
use std::ptr::{NonNull, null, null_mut};
use windows_sys::Win32::Security::Cryptography::{
    CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL, CERT_CHAIN_PARA, CERT_CHAIN_REVOCATION_CHECK_CACHE_ONLY,
    CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT, CERT_CONTEXT, CERT_STORE_ADD_ALWAYS,
    CERT_STORE_PROV_MEMORY, CERT_TRUST_IS_NOT_SIGNATURE_VALID, CERT_TRUST_IS_NOT_TIME_VALID,
    CERT_TRUST_IS_OFFLINE_REVOCATION, CERT_TRUST_IS_PARTIAL_CHAIN, CERT_TRUST_IS_REVOKED,
    CERT_TRUST_IS_UNTRUSTED_ROOT, CERT_TRUST_REVOCATION_STATUS_UNKNOWN,
    CertAddEncodedCertificateToStore, CertCloseStore, CertFreeCertificateChain,
    CertFreeCertificateContext, CertGetCertificateChain, CertOpenStore, X509_ASN_ENCODING,
};

struct Store(NonNull<std::ffi::c_void>);

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: 핸들은 현재 호출에서 직접 연 메모리 저장소이며 다른 소유자가 없습니다.
        unsafe { CertCloseStore(self.0.as_ptr(), 0) };
    }
}

struct Certificate(NonNull<CERT_CONTEXT>);

impl Drop for Certificate {
    fn drop(&mut self) {
        // SAFETY: 추가 시 반환받은 인증서 컨텍스트 참조를 한 번만 해제합니다.
        unsafe { CertFreeCertificateContext(self.0.as_ptr()) };
    }
}

fn add_certificate(store: &Store, der: &[u8]) -> Option<Certificate> {
    let mut context = null_mut();
    let len = u32::try_from(der.len()).ok()?;
    // SAFETY: DER는 len 바이트로 유효하며 출력 포인터는 호출 동안 살아 있습니다.
    // 메모리 저장소는 DER를 복사하고 새 인증서 컨텍스트 참조를 반환합니다.
    let ok = unsafe {
        CertAddEncodedCertificateToStore(
            store.0.as_ptr(),
            X509_ASN_ENCODING,
            der.as_ptr(),
            len,
            CERT_STORE_ADD_ALWAYS,
            &mut context,
        )
    };
    if ok == 0 {
        return None;
    }
    NonNull::new(context).map(Certificate)
}

fn chain_status(leaf: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>]) -> Option<u32> {
    // SAFETY: 메모리 저장소 공급자는 마지막 인자로 NULL을 받고 별도 매개변수가 필요 없습니다.
    let store = Store(NonNull::new(unsafe {
        CertOpenStore(CERT_STORE_PROV_MEMORY, 0, 0, 0, null())
    })?);
    let subject = add_certificate(&store, leaf.as_ref())?;
    for cert in intermediates {
        // 메모리 저장소가 자체 참조를 유지합니다.
        add_certificate(&store, cert.as_ref())?;
    }
    let parameters = CERT_CHAIN_PARA {
        cbSize: u32::try_from(std::mem::size_of::<CERT_CHAIN_PARA>()).ok()?,
        ..Default::default()
    };
    let mut chain = null_mut();
    // SAFETY: 저장소, 리프와 매개변수는 호출 동안 유효합니다. Windows 기본 사용자
    // 체인을 사용하며 추가 인증서는 메모리에만 두고 기존 OS 캐시만 읽습니다.
    let ok = unsafe {
        CertGetCertificateChain(
            null_mut(),
            subject.0.as_ptr(),
            null(),
            store.0.as_ptr(),
            &parameters,
            CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL
                | CERT_CHAIN_REVOCATION_CHECK_CACHE_ONLY
                | CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
            null(),
            &mut chain,
        )
    };
    if ok == 0 || chain.is_null() {
        return None;
    }
    // SAFETY: 성공한 호출이 반환한 유효한 체인의 값을 복사한 후 소유 참조를 해제합니다.
    let status = unsafe {
        let status = (*chain).TrustStatus.dwErrorStatus;
        CertFreeCertificateChain(chain);
        status
    };
    Some(status)
}

pub(super) fn issues(
    leaf: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    time_issue: Issue,
) -> Vec<Issue> {
    let Some(status) = chain_status(leaf, intermediates) else {
        return vec![Issue::Other];
    };
    classify_status(status, time_issue)
}

fn classify_status(status: u32, time_issue: Issue) -> Vec<Issue> {
    const ISSUER: u32 = CERT_TRUST_IS_UNTRUSTED_ROOT | CERT_TRUST_IS_PARTIAL_CHAIN;
    const REPORTED: u32 = ISSUER
        | CERT_TRUST_IS_NOT_TIME_VALID
        | CERT_TRUST_IS_REVOKED
        | CERT_TRUST_IS_NOT_SIGNATURE_VALID;
    const UNAVAILABLE: u32 =
        CERT_TRUST_REVOCATION_STATUS_UNKNOWN | CERT_TRUST_IS_OFFLINE_REVOCATION;
    let mut result = Vec::new();
    if status & ISSUER != 0 {
        result.push(Issue::UnknownIssuer);
    }
    if status & CERT_TRUST_IS_NOT_TIME_VALID != 0 {
        result.push(time_issue);
    }
    if status & CERT_TRUST_IS_REVOKED != 0 {
        result.push(Issue::Revoked);
    }
    if status & CERT_TRUST_IS_NOT_SIGNATURE_VALID != 0 {
        result.push(Issue::BadSignature);
    }
    if status & !(REPORTED | UNAVAILABLE) != 0 {
        result.push(Issue::Other);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_revocation_is_kept_with_expiry_and_unknown_issuer() {
        let status =
            CERT_TRUST_IS_UNTRUSTED_ROOT | CERT_TRUST_IS_NOT_TIME_VALID | CERT_TRUST_IS_REVOKED;
        assert_eq!(
            classify_status(status, Issue::Expired),
            [Issue::UnknownIssuer, Issue::Expired, Issue::Revoked]
        );
    }
}
