//! ExpanDrv 공통 계층: 원격 경로, 오류 모델, `Backend` 트레이트, 설정 모델.

mod backend;
mod cache;
pub mod config;
mod error;
pub mod ftps;
mod path;

pub use backend::{
    Backend, Capabilities, Entry, EntryKind, Quota, UploadHint, UploadSession, WriteSource,
};
pub use cache::remove_drive_cache;
pub use error::{Error, Result, ntstatus};
pub use path::RemotePath;
