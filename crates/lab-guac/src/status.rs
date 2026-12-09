//! Guacamole status codes, and how they map onto WebSocket close frames.
//!
//! guacamole-common-js reads the close *reason* as the decimal Guacamole status code
//! (`parseInt(event.reason)`), falling back to the WebSocket close code, so every close we
//! send carries both, exactly like the Java `GuacamoleWebSocketTunnelEndpoint`.

/// The subset of `GuacamoleStatus` this relay produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Status {
    Success = 0x0000,
    Unsupported = 0x0100,
    ServerError = 0x0200,
    UpstreamTimeout = 0x0202,
    UpstreamError = 0x0203,
    ResourceNotFound = 0x0204,
    UpstreamNotFound = 0x0207,
    UpstreamUnavailable = 0x0208,
    SessionConflict = 0x0209,
    SessionTimeout = 0x020A,
    SessionClosed = 0x020B,
    ClientBadRequest = 0x0300,
    ClientUnauthorized = 0x0301,
    ClientForbidden = 0x0303,
    ClientTimeout = 0x0308,
    ClientOverrun = 0x030D,
    ClientBadType = 0x030F,
}

impl Status {
    pub fn code(self) -> u16 {
        self as u16
    }

    /// The WebSocket close code Guacamole pairs with this status.
    pub fn ws_code(self) -> u16 {
        match self {
            Self::Success | Self::SessionTimeout | Self::SessionClosed => 1000,
            Self::ResourceNotFound | Self::ClientBadRequest | Self::ClientTimeout => 1002,
            Self::ClientBadType => 1003,
            Self::ClientUnauthorized | Self::ClientForbidden => 1008,
            Self::ClientOverrun => 1009,
            _ => 1011,
        }
    }

    /// The close reason guacamole-common-js parses: the status code in decimal.
    pub fn ws_reason(self) -> String {
        self.code().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_guacamole() {
        assert_eq!(Status::UpstreamNotFound.ws_reason(), "519");
        assert_eq!(Status::SessionTimeout.ws_reason(), "522");
        assert_eq!(Status::SessionTimeout.ws_code(), 1000);
        assert_eq!(Status::ClientUnauthorized.code(), 769);
        assert_eq!(Status::Success.ws_code(), 1000);
        assert_eq!(Status::UpstreamTimeout.ws_code(), 1011);
    }
}
