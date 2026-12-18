//! FTPS 전용 검증. 검증되지 않은 핸드셰이크 결과는 FTP 계층으로 넘기지 않습니다.
use super::{FtpError, FtpTls};
use async_trait::async_trait;
use expandrv_core::config::FtpConfig;
use expandrv_core::ftps::{
    FtpCertificate, FtpCertificateError, FtpCertificateIssue as Issue, FtpEndpoint, FtpTlsStage,
};
use expandrv_core::{Error, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::verify_server_name;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_platform_verifier::Verifier;
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use suppaftp::tokio::{AsyncRustlsStream, AsyncTlsConnector};
use suppaftp::tokio_rustls::TlsConnector;
use tokio::net::TcpStream;
use x509_parser::extensions::GeneralName;
use x509_parser::parse_x509_certificate;

#[derive(Debug)]
pub(super) struct Policy {
    endpoint: FtpEndpoint,
    pin: Option<[u8; 32]>,
}

impl Policy {
    pub(super) fn new(cfg: &FtpConfig) -> Result<Self> {
        let approved = cfg.active_trusted_cert();
        if cfg.pinned_cert_sha256.is_some() && cfg.trusted_cert.is_some() {
            return Err(Error::Config(
                "수동 지문과 승인 인증서를 함께 설정할 수 없습니다".into(),
            ));
        }
        let pin = cfg
            .pinned_cert_sha256
            .as_deref()
            .or(approved.map(|cert| cert.sha256.as_str()));
        if cfg.tls == FtpTls::None && pin.is_some() {
            return Err(Error::Config(
                "인증서 지문을 사용하려면 TLS를 선택하세요".into(),
            ));
        }
        Ok(Self {
            endpoint: cfg.endpoint(),
            pin: pin.map(crate::tls::parse_fingerprint).transpose()?,
        })
    }
}

#[derive(Default, Debug)]
pub(super) struct Observation {
    data_stage: bool,
    failure: Option<Box<FtpCertificateError>>,
    candidate_verified: bool,
}

pub(super) type Observations = Arc<Mutex<Observation>>;

pub(super) fn take_failure(observations: &Observations) -> Option<Error> {
    let mut state = observations.lock().unwrap_or_else(|e| e.into_inner());
    let mut failure = state.failure.take()?;
    if failure.can_approve() && !state.candidate_verified {
        add_issue(&mut failure.issues, Issue::Other);
    }
    Some(Error::FtpCertificate(failure))
}

#[derive(Clone)]
pub(super) struct Connector {
    inner: TlsConnector,
    observations: Observations,
}

impl std::fmt::Debug for Connector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtpsConnector").finish_non_exhaustive()
    }
}

impl Connector {
    pub(super) fn new(
        policy: Option<&Arc<Policy>>,
        custom: Option<&Arc<ClientConfig>>,
        observations: Observations,
    ) -> Result<Self> {
        let mut tls = if let Some(custom) = custom {
            (**custom).clone()
        } else {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let platform = Verifier::new(provider.clone()).map_err(tls_config_error)?;
            let verifier = CertificateVerifier {
                policy: policy
                    .cloned()
                    .ok_or_else(|| Error::Config("FTPS 검증 설정이 없습니다".into()))?,
                platform,
                observations: observations.clone(),
            };
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(tls_config_error)?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth()
        };
        // 이 설정은 한 제어 연결과 그 데이터 연결만 공유합니다.
        tls.resumption = rustls::client::Resumption::default();
        Ok(Self {
            inner: TlsConnector::from(Arc::new(tls)),
            observations,
        })
    }
}

fn tls_config_error(error: rustls::Error) -> Error {
    Error::Config(format!("TLS 설정 실패: {error}"))
}

#[async_trait]
impl AsyncTlsConnector for Connector {
    type Stream = AsyncRustlsStream;

    async fn connect(&self, domain: &str, stream: TcpStream) -> suppaftp::FtpResult<Self::Stream> {
        let name = ServerName::try_from(domain.to_owned())
            .map_err(|e| FtpError::SecureError(e.to_string()))?;
        let result = self.inner.connect(name, stream).await;
        let mut state = self.observations.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &state.failure {
            // 승인 후보의 키 소유까지 확인해도 이 연결은 폐기합니다.
            let message = failure.to_string();
            state.candidate_verified = result.is_ok();
            return Err(FtpError::SecureError(message));
        }
        let stream = result.map_err(|e| FtpError::SecureError(e.to_string()))?;
        state.data_stage = true;
        Ok(AsyncRustlsStream::from(stream))
    }
}

#[derive(Debug)]
struct CertificateVerifier {
    policy: Arc<Policy>,
    platform: Verifier,
    observations: Observations,
}

fn fingerprint(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02X}")).collect()
}

fn metadata(der: &CertificateDer<'_>, digest: &[u8]) -> Option<(FtpCertificate, i64, i64)> {
    let (rest, cert) = parse_x509_certificate(der.as_ref()).ok()?;
    if !rest.is_empty() {
        return None;
    }
    let san = cert
        .subject_alternative_name()
        .ok()?
        .map_or_else(Vec::new, |extension| {
            extension
                .value
                .general_names
                .iter()
                .filter_map(|entry| match entry {
                    GeneralName::DNSName(name) => Some((*name).to_owned()),
                    GeneralName::IPAddress(bytes) => {
                        if let Ok(ip) = <[u8; 4]>::try_from(*bytes) {
                            Some(Ipv4Addr::from(ip).to_string())
                        } else {
                            <[u8; 16]>::try_from(*bytes)
                                .ok()
                                .map(|ip| Ipv6Addr::from(ip).to_string())
                        }
                    }
                    _ => None,
                })
                .collect()
        });
    let before = cert.validity().not_before.timestamp();
    let after = cert.validity().not_after.timestamp();
    if before > after {
        return None;
    }
    Some((
        FtpCertificate {
            sha256: fingerprint(digest),
            subject: cert.subject().to_string(),
            issuer: cert.issuer().to_string(),
            not_before: chrono::DateTime::from_timestamp(before, 0)?.to_rfc3339(),
            not_after: chrono::DateTime::from_timestamp(after, 0)?.to_rfc3339(),
            san,
        },
        before,
        after,
    ))
}

fn classify(error: &rustls::Error) -> Issue {
    match error {
        rustls::Error::InvalidCertificate(error) => match error {
            CertificateError::UnknownIssuer => Issue::UnknownIssuer,
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
                Issue::NameMismatch
            }
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => Issue::Expired,
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                Issue::NotValidYet
            }
            CertificateError::BadEncoding => Issue::Malformed,
            CertificateError::Revoked => Issue::Revoked,
            CertificateError::BadSignature => Issue::BadSignature,
            _ => Issue::Other,
        },
        _ => Issue::Other,
    }
}

fn add_issue(issues: &mut Vec<Issue>, issue: Issue) {
    if !issues.contains(&issue) {
        issues.push(issue);
    }
}

impl CertificateVerifier {
    fn record(
        &self,
        digest: &[u8],
        mut issues: Vec<Issue>,
        certificate: Option<FtpCertificate>,
    ) -> bool {
        if self.policy.pin.is_some_and(|pin| pin != digest) {
            add_issue(&mut issues, Issue::Changed);
        }
        let mut state = self.observations.lock().unwrap_or_else(|e| e.into_inner());
        let failure = FtpCertificateError {
            endpoint: self.policy.endpoint.clone(),
            stage: if state.data_stage {
                FtpTlsStage::Data
            } else {
                FtpTlsStage::Control
            },
            issues,
            certificate,
            observed_sha256: fingerprint(digest),
            previous_sha256: self.policy.pin.as_ref().map(|pin| fingerprint(pin)),
        };
        let candidate = failure.can_approve();
        state.failure = Some(Box::new(failure));
        state.candidate_verified = false;
        candidate
    }

    fn signature_result(
        &self,
        der: &CertificateDer<'_>,
        result: Result<HandshakeSignatureValid, rustls::Error>,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        if result.is_err() {
            let mut state = self.observations.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(failure) = &mut state.failure {
                add_issue(&mut failure.issues, Issue::BadSignature);
                return result;
            }
            drop(state);
            let digest = Sha256::digest(der.as_ref());
            self.record(
                &digest,
                vec![Issue::BadSignature],
                metadata(der, &digest).map(|fields| fields.0),
            );
        }
        result
    }
}

impl ServerCertVerifier for CertificateVerifier {
    fn verify_server_cert(
        &self,
        der: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let platform = self
            .platform
            .verify_server_cert(der, intermediates, name, ocsp, now);
        let digest: [u8; 32] = Sha256::digest(der.as_ref()).into();
        let Some((certificate, before, after)) = metadata(der, &digest) else {
            self.record(&digest, vec![Issue::Malformed], None);
            return Err(CertificateError::BadEncoding.into());
        };
        if self.policy.pin.is_none() && platform.is_ok() {
            return platform;
        }
        let mut issues = Vec::new();
        let pin_changed = self.policy.pin.is_some_and(|pin| pin != digest);
        let now_secs = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        if let Err(error) = &platform {
            let issue = match classify(error) {
                Issue::Expired if now_secs < before => Issue::NotValidYet,
                issue => issue,
            };
            add_issue(&mut issues, issue);
        }
        let parsed = ParsedCertificate::try_from(der).inspect_err(|_| {
            self.record(&digest, vec![Issue::Malformed], Some(certificate.clone()));
        })?;
        if verify_server_name(&parsed, name).is_err() {
            add_issue(&mut issues, Issue::NameMismatch);
        }
        if now_secs < before {
            add_issue(&mut issues, Issue::NotValidYet);
        }
        if now_secs > after {
            add_issue(&mut issues, Issue::Expired);
        }

        // Windows의 SSL 정책은 첫 오류만 반환할 수 있습니다. 체인 비트도 검사합니다.
        #[cfg(windows)]
        if platform.is_err() {
            let time_issue = if now_secs < before {
                Issue::NotValidYet
            } else {
                Issue::Expired
            };
            for issue in super::windows_trust::issues(der, intermediates, time_issue) {
                add_issue(&mut issues, issue);
            }
        }
        #[cfg(not(windows))]
        if platform.is_err()
            && (now_secs < before || now_secs > after)
            && let Ok(seconds) = u64::try_from(now_secs.clamp(before, after))
            && let Err(error) = self.platform.verify_server_cert(
                der,
                intermediates,
                name,
                ocsp,
                UnixTime::since_unix_epoch(std::time::Duration::from_secs(seconds)),
            )
        {
            add_issue(&mut issues, classify(&error));
        }

        let hard_failure = issues.iter().any(|issue| {
            matches!(
                issue,
                Issue::Malformed | Issue::Revoked | Issue::BadSignature | Issue::Other
            )
        });
        if !pin_changed && self.policy.pin.is_some() && !hard_failure {
            return Ok(ServerCertVerified::assertion());
        }
        if self.record(&digest, issues, Some(certificate)) {
            // TLS 서명까지 확인한 뒤 Connector에서 승인 후보의 소켓을 폐기합니다.
            return Ok(ServerCertVerified::assertion());
        }
        Err(platform
            .err()
            .unwrap_or_else(|| CertificateError::ApplicationVerificationFailure.into()))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        der: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.signature_result(
            der,
            self.platform
                .verify_tls12_signature(message, der, signature),
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        der: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.signature_result(
            der,
            self.platform
                .verify_tls13_signature(message, der, signature),
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.platform.supported_verify_schemes()
    }
}
