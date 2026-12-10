//! What a rebind reads of a user service that a previous binding left: its
//! registration file, as Quip renders one.

use super::{ServiceError, ServicePlatform, ServiceResult, format, ownership};
use std::{
    io,
    path::{Path, PathBuf},
};

/// The limit the service commands read a registration file with.
const MAX_REGISTRATION_BYTES: usize = 128 * 1024;

/// A user service registration file read as Quip renders one.
pub(crate) struct RegisteredService {
    pub label: String,
    pub program: PathBuf,
    pub contents: Vec<u8>,
}

/// Read the registration at `file` as Quip renders one for `platform`, or
/// `None` when there is none. Anything that is not a private regular file of
/// this user, or not in the form Quip writes, is an error.
pub(crate) fn registered_service(
    platform: ServicePlatform,
    file: &Path,
) -> ServiceResult<Option<RegisteredService>> {
    let contents = match ownership::read_private(file, MAX_REGISTRATION_BYTES) {
        Ok(contents) => contents,
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let text = std::str::from_utf8(&contents).ok();
    let (label, program) = text
        .and_then(|text| match platform {
            ServicePlatform::Launchd => format::launchd_identity(text),
            ServicePlatform::Systemd => format::systemd_identity(text),
        })
        .ok_or_else(|| {
            ServiceError::Ownership("the registration is not in the form Quip writes".into())
        })?;
    Ok(Some(RegisteredService {
        label,
        program: program.into(),
        contents,
    }))
}
