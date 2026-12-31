use std::fmt;
use zip::result::ZipError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Success = 0,
    Input = 2,
    Password = 3,
    Policy = 4,
    Corrupt = 5,
    Cancelled = 6,
    Io = 7,
}
impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Success => "ok",
            Self::Input => "input",
            Self::Password => "password_required",
            Self::Policy => "policy",
            Self::Corrupt => "corrupt",
            Self::Cancelled => "cancelled",
            Self::Io => "io",
        })
    }
}
impl Status {
    pub fn classify(e: &anyhow::Error) -> Self {
        if e.is::<super::Cancelled>() {
            return Self::Cancelled;
        }
        if let Some(s) = e.downcast_ref::<Self>() {
            return *s;
        }
        if let Some(z) = e.downcast_ref::<ZipError>() {
            return match z {
                ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED)
                | ZipError::InvalidPassword => Self::Password,
                ZipError::UnsupportedArchive(_) | ZipError::CompressionMethodNotSupported(_) => {
                    Self::Policy
                }
                ZipError::Io(err) => Self::read_error(err),
                _ => Self::Corrupt,
            };
        }
        if let Some(err) = e.downcast_ref::<std::io::Error>() {
            return match err.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput => Self::Input,
                std::io::ErrorKind::AlreadyExists => Self::Policy,
                _ => Self::Io,
            };
        }
        Self::Input
    }
    pub(crate) fn read_error(e: &std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        match e.kind() {
            PermissionDenied | OutOfMemory | TimedOut | NotConnected => Self::Io,
            _ => Self::Corrupt,
        }
    }
}
