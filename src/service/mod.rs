pub mod routing;
pub mod session;

use std::{net::SocketAddr, sync::Arc};

use crate::codec::{
    crypto::Password,
    message::attributes::{PasswordAlgorithm, error::ErrorType},
};

use self::{
    routing::Router,
    session::{Identifier, SessionManager, SessionManagerOptions, ports::PortRange},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    Udp,
    Tcp,
}

impl std::fmt::Display for Transport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Transport::Udp => formatter.write_str("UDP"),
            Transport::Tcp => formatter.write_str("TCP"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InterfaceAddr {
    pub addr: SocketAddr,
    pub external: SocketAddr,
    pub transport: Transport,
}

/// Why a request failed authentication, reported by `ServiceHandler::on_auth_failure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthFailure {
    /// No MESSAGE-INTEGRITY: the challenge every client's first request gets.
    NoIntegrity,
    /// USERNAME, REALM or NONCE missing, or a password algorithm the server did not offer.
    BadRequest,
    WrongRealm,
    StaleNonce,
    InvalidNonce,
    UnknownUser,
    BadIntegrity,
    /// A username other than the one the 5-tuple authenticated with.
    WrongCredentials,
    /// A REST username past its expiry, refused only on Allocate.
    ExpiredCredentials,
}

impl AuthFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoIntegrity => "no-integrity",
            Self::BadRequest => "bad-request",
            Self::WrongRealm => "wrong-realm",
            Self::StaleNonce => "stale-nonce",
            Self::InvalidNonce => "invalid-nonce",
            Self::UnknownUser => "unknown-user",
            Self::BadIntegrity => "bad-integrity",
            Self::WrongCredentials => "wrong-credentials",
            Self::ExpiredCredentials => "expired-credentials",
        }
    }
}

pub trait ServiceHandler: Send + Sync + 'static {
    fn get_password(
        &self,
        id: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> impl Future<Output = Option<Password>> + Send;

    /// Most live allocations one username may hold; 0 means no limit.
    fn max_allocations_per_user(&self) -> usize {
        0
    }

    /// Most live allocations one client IP address may hold; 0 means no limit.
    fn max_allocations_per_ip(&self) -> usize {
        0
    }

    /// The password of `username` as RFC 8265 (OpaqueString) processing gives it, for a request
    /// whose integrity did not verify with `get_password`; `None` when it would be the same.
    ///
    /// Clients differ here: browsers hash the raw bytes of a password, strict ones the processed
    /// form, so a non-ASCII password has two keys.
    #[allow(unused_variables)]
    fn alternate_password(
        &self,
        id: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> impl Future<Output = Option<Password>> + Send {
        async { None }
    }

    /// A request failed authentication; the error response follows.
    #[allow(unused_variables)]
    fn on_auth_failure(&self, failure: AuthFailure) {}

    /// An error response is about to be sent.
    #[allow(unused_variables)]
    fn on_error_response(&self, error: ErrorType) {}

    /// Whether the server is draining: a new allocation is refused, the running ones go on.
    fn draining(&self) -> bool {
        false
    }

    /// Longest allocation lifetime granted, in seconds.
    fn max_lifetime(&self) -> u32 {
        session::MAX_SESSION_LIFETIME as u32
    }

    /// Whether an Allocate with a new transaction ID on a held allocation gets 437 (RFC 8656
    /// §7.2) instead of the allocation as it is.
    fn strict_allocate_mismatch(&self) -> bool {
        false
    }

    /// Whether `username` may no longer allocate. Only Allocate checks it, so running calls
    /// keep their allocation.
    #[allow(unused_variables)]
    fn credentials_expired(&self, username: &str) -> bool {
        false
    }

    /// allocate request
    ///
    /// [rfc8489](https://tools.ietf.org/html/rfc8489)
    ///
    /// In all cases, the server SHOULD only allocate ports from the range
    /// 49152 - 65535 (the Dynamic and/or Private Port range [PORT-NUMBERS]),
    /// unless the TURN server application knows, through some means not
    /// specified here, that other applications running on the same host as
    /// the TURN server application will not be impacted by allocating ports
    /// outside this range.  This condition can often be satisfied by running
    /// the TURN server application on a dedicated machine and/or by
    /// arranging that any other applications on the machine allocate ports
    /// before the TURN server application starts.  In any case, the TURN
    /// server SHOULD NOT allocate ports in the range 0 - 1023 (the Well-
    /// Known Port range) to discourage clients from using TURN to run
    /// standard services.
    #[allow(unused_variables)]
    fn on_allocated(&self, id: &Identifier, username: &str, port: u16) {}

    /// channel binding request
    ///
    /// The server MAY impose restrictions on the IP address and port values
    /// allowed in the XOR-PEER-ADDRESS attribute; if a value is not allowed,
    /// the server rejects the request with a 403 (Forbidden) error.
    ///
    /// If the request is valid, but the server is unable to fulfill the
    /// request due to some capacity limit or similar, the server replies
    /// with a 508 (Insufficient Capacity) error.
    ///
    /// Otherwise, the server replies with a ChannelBind success response.
    /// There are no required attributes in a successful ChannelBind
    /// response.
    ///
    /// If the server can satisfy the request, then the server creates or
    /// refreshes the channel binding using the channel number in the
    /// CHANNEL-NUMBER attribute and the transport address in the XOR-PEER-
    /// ADDRESS attribute.  The server also installs or refreshes a
    /// permission for the IP address in the XOR-PEER-ADDRESS attribute as
    /// described in Section 9.
    ///
    /// NOTE: A server need not do anything special to implement
    /// idempotency of ChannelBind requests over UDP using the
    /// "stateless stack approach".  Retransmitted ChannelBind requests
    /// will simply refresh the channel binding and the corresponding
    /// permission.  Furthermore, the client must wait 5 minutes before
    /// binding a previously bound channel number or peer address to a
    /// different channel, eliminating the possibility that the
    /// transaction would initially fail but succeed on a
    /// retransmission.
    #[allow(unused_variables)]
    fn on_channel_bind(&self, id: &Identifier, username: &str, channel: u16) {}

    /// create permission request
    ///
    /// [rfc8489](https://tools.ietf.org/html/rfc8489)
    ///
    /// When the server receives the CreatePermission request, it processes
    /// as per [Section 5](https://tools.ietf.org/html/rfc8656#section-5)
    /// plus the specific rules mentioned here.
    ///
    /// The message is checked for validity.  The CreatePermission request
    /// MUST contain at least one XOR-PEER-ADDRESS attribute and MAY contain
    /// multiple such attributes.  If no such attribute exists, or if any of
    /// these attributes are invalid, then a 400 (Bad Request) error is
    /// returned.  If the request is valid, but the server is unable to
    /// satisfy the request due to some capacity limit or similar, then a 508
    /// (Insufficient Capacity) error is returned.
    ///
    /// If an XOR-PEER-ADDRESS attribute contains an address of an address
    /// family that is not the same as that of a relayed transport address
    /// for the allocation, the server MUST generate an error response with
    /// the 443 (Peer Address Family Mismatch) response code.
    ///
    /// The server MAY impose restrictions on the IP address allowed in the
    /// XOR-PEER-ADDRESS attribute; if a value is not allowed, the server
    /// rejects the request with a 403 (Forbidden) error.
    ///
    /// If the message is valid and the server is capable of carrying out the
    /// request, then the server installs or refreshes a permission for the
    /// IP address contained in each XOR-PEER-ADDRESS attribute as described
    /// in [Section 9](https://tools.ietf.org/html/rfc8656#section-9).  
    /// The port portion of each attribute is ignored and may be any arbitrary
    /// value.
    ///
    /// The server then responds with a CreatePermission success response.
    /// There are no mandatory attributes in the success response.
    ///
    /// NOTE: A server need not do anything special to implement
    /// idempotency of CreatePermission requests over UDP using the
    /// "stateless stack approach".  Retransmitted CreatePermission
    /// requests will simply refresh the permissions.
    #[allow(unused_variables)]
    fn on_create_permission(&self, id: &Identifier, username: &str, ports: &[u16]) {}

    /// refresh request
    ///
    /// If the server receives a Refresh Request with a REQUESTED-ADDRESS-
    /// FAMILY attribute and the attribute value does not match the address
    /// family of the allocation, the server MUST reply with a 443 (Peer
    /// Address Family Mismatch) Refresh error response.
    ///
    /// The server computes a value called the "desired lifetime" as follows:
    /// if the request contains a LIFETIME attribute and the attribute value
    /// is zero, then the "desired lifetime" is zero.  Otherwise, if the
    /// request contains a LIFETIME attribute, then the server computes the
    /// minimum of the client's requested lifetime and the server's maximum
    /// allowed lifetime.  If this computed value is greater than the default
    /// lifetime, then the "desired lifetime" is the computed value.
    /// Otherwise, the "desired lifetime" is the default lifetime.
    ///
    /// Subsequent processing depends on the "desired lifetime" value:
    ///
    /// * If the "desired lifetime" is zero, then the request succeeds and
    ///   the allocation is deleted.
    ///
    /// * If the "desired lifetime" is non-zero, then the request succeeds
    ///   and the allocation's time-to-expiry is set to the "desired
    ///   lifetime".
    ///
    /// If the request succeeds, then the server sends a success response
    /// containing:
    ///
    /// * A LIFETIME attribute containing the current value of the time-to-
    ///   expiry timer.
    ///
    /// NOTE: A server need not do anything special to implement
    /// idempotency of Refresh requests over UDP using the "stateless
    /// stack approach".  Retransmitted Refresh requests with a non-
    /// zero "desired lifetime" will simply refresh the allocation.  A
    /// retransmitted Refresh request with a zero "desired lifetime"
    /// will cause a 437 (Allocation Mismatch) response if the
    /// allocation has already been deleted, but the client will treat
    /// this as equivalent to a success response (see below).
    #[allow(unused_variables)]
    fn on_refresh(&self, id: &Identifier, username: &str, lifetime: u32) {}

    /// session destroy
    ///
    /// Triggered when the session leaves from the turn. Possible reasons: the
    /// session life cycle has expired, external active deletion, or active
    /// exit of the session.
    #[allow(unused_variables)]
    fn on_destroy(&self, id: &Identifier, username: &str) {}
}

pub struct ServiceOptions<T> {
    pub port_range: PortRange,
    pub realm: String,
    pub interfaces: Vec<InterfaceAddr>,
    pub handler: T,
}

/// Turn service.
#[derive(Clone)]
pub struct Service<T> {
    interfaces: Arc<Vec<InterfaceAddr>>,
    manager: Arc<SessionManager<T>>,
    software: String,
    realm: String,
    handler: T,
}

impl<T> Service<T>
where
    T: ServiceHandler + Clone,
{
    /// Create turn service.
    pub fn new(options: ServiceOptions<T>) -> Self {
        Self {
            manager: SessionManager::new(SessionManagerOptions {
                port_range: options.port_range,
                handler: options.handler.clone(),
            }),
            interfaces: Arc::new(options.interfaces),
            software: crate::SOFTWARE.to_string(),
            handler: options.handler,
            realm: options.realm,
        }
    }

    /// create a router.
    pub fn make_router(&self, id: Identifier) -> Router<T> {
        Router::new(self, id)
    }

    pub fn get_session_manager(&self) -> &SessionManager<T> {
        &self.manager
    }
}
