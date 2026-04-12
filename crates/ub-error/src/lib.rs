use thiserror::Error;

/// Unified error type for the UniBus Toy protocol stack.
///
/// Maps 1-to-1 with the `UB_ERR_*` codes defined in REQUIREMENTS §5.10.
/// Uses `String` for wrapped errors (instead of `io::Error`) to keep `Clone`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UbError {
    #[error("address invalid")]
    AddrInvalid,

    #[error("permission denied")]
    PermDenied,

    #[error("alignment error: address must be 8-byte aligned for atomic ops")]
    Alignment,

    #[error("link down")]
    LinkDown,

    #[error("no resources available")]
    NoResources,

    #[error("operation timed out")]
    Timeout,

    #[error("payload too large")]
    PayloadTooLarge,

    /// WR flushed because the Jetty was destroyed or the peer went down.
    #[error("work request flushed")]
    Flushed,

    #[error("internal error: {0}")]
    Internal(String),

    #[error("io error: {0}")]
    Io(String),
}

impl From<std::io::Error> for UbError {
    fn from(e: std::io::Error) -> Self {
        UbError::Io(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display() {
        assert_eq!(UbError::AddrInvalid.to_string(), "address invalid");
        assert_eq!(UbError::LinkDown.to_string(), "link down");
        assert_eq!(
            UbError::Internal("oops".into()).to_string(),
            "internal error: oops"
        );
    }

    #[test]
    fn from_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let ub_err = UbError::from(io_err);
        assert!(matches!(ub_err, UbError::Io(_)));
        assert!(ub_err.to_string().contains("refused"));
    }

    #[test]
    fn clone_and_eq() {
        let e = UbError::Timeout;
        assert_eq!(e.clone(), e);
        assert_ne!(UbError::Timeout, UbError::LinkDown);
    }
}
