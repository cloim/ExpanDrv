use crate::config::FtpTls;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpEndpoint {
    pub host: String,
    pub port: u16,
    pub tls: FtpTls,
}

impl FtpEndpoint {
    pub fn new(host: &str, port: u16, tls: FtpTls) -> Self {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        let ip_text = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(&host);
        let host = ip_text
            .parse::<IpAddr>()
            .map_or_else(|_| host.clone(), |ip| ip.to_string());
        Self { host, port, tls }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FtpTrustedCertificate {
    pub sha256: String,
    pub endpoint: FtpEndpoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpCertificate {
    pub sha256: String,
    pub subject: String,
    pub issuer: String,
    pub not_before: String,
    pub not_after: String,
    pub san: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FtpCertificateIssue {
    UnknownIssuer,
    NameMismatch,
    Expired,
    NotValidYet,
    Changed,
    Malformed,
    Revoked,
    BadSignature,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FtpTlsStage {
    Control,
    Data,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpCertificateError {
    pub endpoint: FtpEndpoint,
    pub stage: FtpTlsStage,
    pub issues: Vec<FtpCertificateIssue>,
    pub certificate: Option<FtpCertificate>,
    pub observed_sha256: String,
    pub previous_sha256: Option<String>,
}

impl FtpCertificateError {
    pub fn can_approve(&self) -> bool {
        use FtpCertificateIssue::*;
        self.stage == FtpTlsStage::Control
            && self.certificate.is_some()
            && !self.issues.is_empty()
            && self.issues.iter().all(|issue| {
                matches!(
                    issue,
                    UnknownIssuer | NameMismatch | Expired | NotValidYet | Changed
                )
            })
    }
}

impl std::fmt::Display for FtpCertificateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "FTPS 인증서 확인 실패 ({}:{}, {:?}): {:?}",
            self.endpoint.host, self.endpoint.port, self.stage, self.issues
        )
    }
}
