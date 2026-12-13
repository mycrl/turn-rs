use std::{net::SocketAddr, sync::Arc};

use bytes::BytesMut;
use rand::seq::IteratorRandom;

use super::{
    AuthFailure, InterfaceAddr, Service, ServiceHandler,
    session::{BindError, Identifier, NonceStatus, Relay, SessionManager},
};

use crate::codec::{
    DecodeResult, Decoder,
    channel_data::ChannelData,
    crypto::Password,
    message::{
        Message, MessageEncoder,
        attributes::{
            address::{IpAddrExt, IpFamily},
            error::ErrorType,
            *,
        },
        methods::*,
    },
};

struct Request<'a, 'b, T, M>
where
    T: ServiceHandler,
{
    response_buffer: &'b mut BytesMut,
    state: &'a RouterState<T>,
    payload: &'a M,
}

impl<'a, 'b, T> Request<'a, 'b, T, Message<'a>>
where
    T: ServiceHandler,
{
    // Verify the IP address specified by the client in the request, such as the
    // peer address used when creating permissions and binding channels. Currently,
    // only peer addresses that are local addresses of the TURN server are allowed;
    // arbitrary addresses are not permitted.
    //
    // Allowing arbitrary addresses would pose security risks, such as enabling
    // the TURN server to forward data to any target.
    // Reports why authentication failed and passes on the error to answer with.
    fn fail(&self, failure: AuthFailure, error: ErrorType) -> ErrorType {
        self.state.handler.on_auth_failure(failure);

        error
    }

    #[inline(always)]
    fn verify_ip(&self, address: &SocketAddr) -> bool {
        self.state
            .interfaces
            .iter()
            .any(|item| item.external.ip() == address.ip())
    }

    // The key for the HMAC depends on whether long-term or short-term
    // credentials are in use.  For long-term credentials, the key is 16
    // bytes:
    //
    // key = MD5(username ":" realm ":" SASLprep(password))
    //
    // That is, the 16-byte key is formed by taking the MD5 hash of the
    // result of concatenating the following five fields: (1) the username,
    // with any quotes and trailing nulls removed, as taken from the
    // USERNAME attribute (in which case SASLprep has already been applied);
    // (2) a single colon; (3) the realm, with any quotes and trailing nulls
    // removed; (4) a single colon; and (5) the password, with any trailing
    // nulls removed and after processing using SASLprep.  For example, if
    // the username was 'user', the realm was 'realm', and the password was
    // 'pass', then the 16-byte HMAC key would be the result of performing
    // an MD5 hash on the string 'user:realm:pass', the resulting hash being
    // 0x8493fbc53ba582fb4c044c456bdc40eb.
    //
    // For short-term credentials:
    //
    // key = SASLprep(password)
    //
    // where MD5 is defined in RFC 1321 [RFC1321] and SASLprep() is defined
    // in RFC 4013 [RFC4013].
    //
    // The structure of the key when used with long-term credentials
    // facilitates deployment in systems that also utilize SIP.  Typically,
    // SIP systems utilizing SIP's digest authentication mechanism do not
    // actually store the password in the database.  Rather, they store a
    // value called H(A1), which is equal to the key defined above.
    //
    // Based on the rules above, the hash used to construct MESSAGE-
    // INTEGRITY includes the length field from the STUN message header.
    // Prior to performing the hash, the MESSAGE-INTEGRITY attribute MUST be
    // inserted into the message (with dummy content).  The length MUST then
    // be set to point to the length of the message up to, and including,
    // the MESSAGE-INTEGRITY attribute itself, but excluding any attributes
    // after it.  Once the computation is performed, the value of the
    // MESSAGE-INTEGRITY attribute can be filled in, and the value of the
    // length in the STUN header can be set to its correct value -- the
    // length of the entire message.  Similarly, when validating the
    // MESSAGE-INTEGRITY, the length field should be adjusted to point to
    // the end of the MESSAGE-INTEGRITY attribute prior to calculating the
    // HMAC.  Such adjustment is necessary when attributes, such as
    // FINGERPRINT, appear after MESSAGE-INTEGRITY.
    #[inline(always)]
    //
    // Checks follow RFC 8489 §9.2.4; no session state is kept for a request that fails them.
    async fn verify(&self) -> Result<(&'a str, Password), ErrorType> {
        if self.payload.get::<MessageIntegrity>().is_none()
            && self.payload.get::<MessageIntegritySha256>().is_none()
        {
            return Err(self.fail(AuthFailure::NoIntegrity, ErrorType::Unauthorized));
        }

        let (Some(username), Some(realm), Some(nonce)) = (
            self.payload.get::<UserName>(),
            self.payload.get::<Realm>(),
            self.payload.get::<Nonce>(),
        ) else {
            return Err(self.fail(AuthFailure::BadRequest, ErrorType::BadRequest));
        };

        if realm != self.state.realm {
            return Err(self.fail(AuthFailure::WrongRealm, ErrorType::Unauthorized));
        }

        let manager = &self.state.manager;
        // Our nonces carry the "Password algorithms" bit, so a client either names no algorithm
        // (MD5) or echoes our list and picks from it (RFC 8489 §9.2.4).
        let algorithm = match (
            self.payload.get::<PasswordAlgorithms>(),
            self.payload.get::<PasswordAlgorithm>(),
        ) {
            (None, None) => PasswordAlgorithm::Md5,
            (Some(list), Some(it)) if list == PASSWORD_ALGORITHMS && list.contains(&it) => it,
            _ => return Err(self.fail(AuthFailure::BadRequest, ErrorType::BadRequest)),
        };

        let Some(credential) = manager
            .credential(&self.state.id, username, algorithm, nonce)
            .await
        else {
            return Err(self.fail(AuthFailure::UnknownUser, ErrorType::Unauthorized));
        };

        let password = if self.payload.verify(&credential.password).is_ok() {
            credential.password
        } else if let Some(alternate) = manager
            .alternate_password(&self.state.id, username, algorithm)
            .await
            && self.payload.verify(&alternate).is_ok()
        {
            alternate
        } else {
            return Err(self.fail(AuthFailure::BadIntegrity, ErrorType::Unauthorized));
        };

        match credential.nonce {
            NonceStatus::Valid => {}
            NonceStatus::Stale => {
                manager.rotate_stale_nonce(&self.state.id);

                return Err(self.fail(AuthFailure::StaleNonce, ErrorType::StaleNonce));
            }
            NonceStatus::Invalid => {
                return Err(self.fail(AuthFailure::InvalidNonce, ErrorType::Unauthorized));
            }
        }

        if !credential.cached {
            manager
                .authenticate(&self.state.id, username, password)
                .map_err(|_| {
                    self.fail(AuthFailure::WrongCredentials, ErrorType::WrongCredentials)
                })?;
        }

        Ok((username, password))
    }
}

/// Supported password algorithms, most preferred first.
const PASSWORD_ALGORITHMS: [PasswordAlgorithm; 2] =
    [PasswordAlgorithm::Sha256, PasswordAlgorithm::Md5];

/// The route result.
#[derive(Debug)]
pub struct RouteResult {
    /// if the method is None, the response is a channel data response
    pub method: Option<Method>,
    /// the relay target of the response
    pub relay: Option<Identifier>,
}

pub(crate) struct RouterState<T>
where
    T: ServiceHandler,
{
    pub id: Identifier,
    pub realm: String,
    pub software: String,
    pub manager: Arc<SessionManager<T>>,
    pub interfaces: Arc<Vec<InterfaceAddr>>,
    pub handler: T,
}

pub struct Router<T>
where
    T: ServiceHandler,
{
    state: RouterState<T>,
    decoder: Decoder,
}

impl<T> Router<T>
where
    T: ServiceHandler + Clone,
{
    pub fn new(service: &Service<T>, id: Identifier) -> Self {
        Self {
            decoder: Decoder::default(),
            state: RouterState {
                interfaces: service.interfaces.clone(),
                software: service.software.clone(),
                handler: service.handler.clone(),
                manager: service.manager.clone(),
                realm: service.realm.clone(),
                id,
            },
        }
    }

    pub async fn route(
        &mut self,
        bytes: &[u8],
        response_buffer: &mut BytesMut,
    ) -> Result<Option<RouteResult>, crate::codec::Error> {
        Ok(match self.decoder.decode(bytes)? {
            DecodeResult::ChannelData(channel) => channel_data(Request {
                state: &self.state,
                payload: &channel,
                response_buffer,
            }),
            DecodeResult::Message(message) => {
                let req = Request {
                    state: &self.state,
                    payload: &message,
                    response_buffer,
                };

                // RFC 3489 clients (no magic cookie) only get Binding (RFC 8489 §12).
                if req.payload.transaction_id().len() == 16
                    && req.payload.method() != BINDING_REQUEST
                {
                    return Ok(None);
                }

                match req.payload.method() {
                    BINDING_REQUEST => binding(req),
                    SEND_INDICATION => indication(req),
                    ALLOCATE_REQUEST
                    | CREATE_PERMISSION_REQUEST
                    | CHANNEL_BIND_REQUEST
                    | REFRESH_REQUEST => authenticated(req).await,
                    _ => None,
                }
            }
        })
    }
}

// Authenticated requests share the RFC 8489 authentication and unknown-attribute flow before
// dispatching to their method handler.
async fn authenticated<T>(req: Request<'_, '_, T, Message<'_>>) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let (username, password) = match req.verify().await {
        Ok(it) => it,
        Err(e) => return reject(req, e),
    };

    if !req.payload.unknown_attributes().is_empty() {
        return reject_signed(req, ErrorType::UnknownAttribute, &password);
    }

    match req.payload.method() {
        ALLOCATE_REQUEST => allocate(req, username, password).await,
        CREATE_PERMISSION_REQUEST => create_permission(req, username, password).await,
        CHANNEL_BIND_REQUEST => channel_bind(req, username, password).await,
        REFRESH_REQUEST => refresh(req, username, password).await,
        _ => None,
    }
}

fn reject<T>(req: Request<'_, '_, T, Message<'_>>, error: ErrorType) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    respond_error(req, error, None)
}

// Errors after a successful integrity check are signed with the same key (RFC 8489 §9.2.4).
fn reject_signed<T>(
    req: Request<'_, '_, T, Message<'_>>,
    error: ErrorType,
    password: &Password,
) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    respond_error(req, error, Some(password))
}

fn respond_error<T>(
    req: Request<'_, '_, T, Message<'_>>,
    error: ErrorType,
    password: Option<&Password>,
) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let method = req.payload.method().error()?;

    req.state.handler.on_error_response(error);

    {
        let mut message = MessageEncoder::extend(method, req.payload, req.response_buffer);

        message.append::<ErrorCode>(ErrorCode::from(error));

        if error == ErrorType::UnknownAttribute {
            message.append::<UnknownAttributes>(req.payload.unknown_attributes().to_vec());
        }

        // Both challenges carry what the client needs to retry.
        if error == ErrorType::Unauthorized || error == ErrorType::StaleNonce {
            message.append::<Realm>(&req.state.realm);
            message.append::<Nonce>(
                req.state
                    .manager
                    .get_session_or_default(&req.state.id)
                    .get_ref()?
                    .nonce(),
            );
            message.append::<PasswordAlgorithms>(PASSWORD_ALGORITHMS.to_vec());
        }

        message.flush(password).ok()?;
    }

    Some(RouteResult {
        method: Some(method),
        relay: None,
    })
}

/// [rfc8489](https://tools.ietf.org/html/rfc8489)
///
/// In the Binding request/response transaction, a Binding request is
/// sent from a STUN client to a STUN server.  When the Binding request
/// arrives at the STUN server, it may have passed through one or more
/// NATs between the STUN client and the STUN server (in Figure 1, there
/// are two such NATs).  As the Binding request message passes through a
/// NAT, the NAT will modify the source transport address (that is, the
/// source IP address and the source port) of the packet.  As a result,
/// the source transport address of the request received by the server
/// will be the public IP address and port created by the NAT closest to
/// the server.  This is called a "reflexive transport address".  The
/// STUN server copies that source transport address into an XOR-MAPPED-
/// ADDRESS attribute in the STUN Binding response and sends the Binding
/// response back to the STUN client.  As this packet passes back through
/// a NAT, the NAT will modify the destination transport address in the
/// IP header, but the transport address in the XOR-MAPPED-ADDRESS
/// attribute within the body of the STUN response will remain untouched.
/// In this way, the client can learn its reflexive transport address
/// allocated by the outermost NAT with respect to the STUN server.
fn binding<T>(req: Request<'_, '_, T, Message<'_>>) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let unknown = req.payload.unknown_attributes();
    let unsupported = if req.payload.transaction_id().len() == 16 {
        unknown.iter().copied().any(|kind| kind != 0x0003)
    } else {
        !unknown.is_empty()
    };

    if unsupported {
        return reject(req, ErrorType::UnknownAttribute);
    }

    {
        let mut message =
            MessageEncoder::extend(BINDING_RESPONSE, req.payload, req.response_buffer);

        // RFC 3489 has no XOR-MAPPED-ADDRESS or RESPONSE-ORIGIN, and would refuse the former.
        if req.payload.transaction_id().len() == 12 {
            message.append::<XorMappedAddress>(req.state.id.source);
            message.append::<MappedAddress>(req.state.id.source);
            message.append::<ResponseOrigin>(req.state.id.external);
        } else {
            message.append::<MappedAddress>(req.state.id.source);
        }

        message.append::<Software>(&req.state.software);
        message.flush(None).ok()?;
    }

    Some(RouteResult {
        method: Some(BINDING_RESPONSE),
        relay: None,
    })
}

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
/// standard contexts.
async fn allocate<T>(
    req: Request<'_, '_, T, Message<'_>>,
    username: &str,
    password: Password,
) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let requested_family = req.payload.get::<RequestedAddressFamily>();

    // The relay is UDP whatever the client's connection is, so only the protocol number matters;
    // the three bytes after it are reserved and ignored on receipt.
    let protocol = match req.payload.get_for_type(AttributeType::RequestedTransport) {
        Some(&[protocol, _, _, _]) => protocol,
        _ => return reject_signed(req, ErrorType::BadRequest, &password),
    };

    // A family other than IPv4 or IPv6 is unsupported (RFC 6156 §4.1.1), not an absent attribute.
    if requested_family.is_none()
        && req
            .payload
            .get_for_type(AttributeType::RequestedAddressFamily)
            .is_some()
    {
        return reject_signed(req, ErrorType::AddressFamilyNotSupported, &password);
    }

    // Unsigned 401, as for any credentials the server does not accept.
    if req.state.handler.credentials_expired(username) {
        req.state
            .handler
            .on_auth_failure(AuthFailure::ExpiredCredentials);

        return reject(req, ErrorType::Unauthorized);
    }

    // A retransmission gets the first response again; any other Allocate finds the 5-tuple in use.
    match req
        .state
        .manager
        .allocation_replay(&req.state.id, req.payload.transaction_id())
    {
        super::session::AllocateReplay::Fresh => {}
        super::session::AllocateReplay::Retransmission(response) => {
            req.response_buffer.clear();
            req.response_buffer.extend_from_slice(&response);

            return Some(RouteResult {
                method: Some(ALLOCATE_RESPONSE),
                relay: None,
            });
        }
        super::session::AllocateReplay::Mismatch
            if req.state.handler.strict_allocate_mismatch() =>
        {
            return reject_signed(req, ErrorType::AllocationMismatch, &password);
        }
        // Not strict: return the allocation as it is, so a restarted client is not locked out.
        super::session::AllocateReplay::Mismatch => {}
    }

    // 17 is UDP; TCP relaying (RFC 6062) is not supported.
    if protocol != 17 {
        return reject_signed(req, ErrorType::UnsupportedTransportAddress, &password);
    }

    // IPv4 unless the client asks otherwise. A server without an IPv4 address has none to give
    // for that default, so it hands out its own address instead.
    let family = requested_family.unwrap_or(IpFamily::V4);
    let connection_ip = req.state.id.external.ip();
    let Some(xor_relayed_ip) = Some(connection_ip)
        .filter(|ip| ip.family() == family)
        .or_else(|| {
            req.state
                .interfaces
                .iter()
                .map(|addr| addr.external.ip())
                .filter(|ip| ip.family() == family)
                .choose(&mut rand::rng())
        })
        .or_else(|| requested_family.is_none().then_some(connection_ip))
    else {
        return reject_signed(req, ErrorType::AddressFamilyNotSupported, &password);
    };

    let lifetime = super::session::clamp_lifetime_within(
        req.payload.get::<Lifetime>(),
        req.state.handler.max_lifetime(),
    );

    let held = req.state.manager.has_allocation(&req.state.id);

    if !held && req.state.handler.draining() {
        return reject_signed(req, ErrorType::InsufficientCapacity, &password);
    }

    let port = match req
        .state
        .manager
        .try_allocate(&req.state.id, Some(lifetime))
    {
        Ok(port) => port,
        Err(super::session::AllocateError::NoPorts) => {
            return reject_signed(req, ErrorType::InsufficientCapacity, &password);
        }
        Err(_) => return reject_signed(req, ErrorType::AllocationQuotaReached, &password),
    };

    let xor_relayed_ip = req.state.manager.relayed_ip(&req.state.id, xor_relayed_ip);

    // A held allocation is extended like a Refresh, so the LIFETIME answered is true.
    if held {
        req.state
            .manager
            .refresh_allocation(&req.state.id, Some(lifetime));
    }

    // Announcing a held allocation again would reset its statistics and count it twice.
    if !held {
        req.state
            .handler
            .on_allocated(&req.state.id, username, port);
    }

    {
        let mut message =
            MessageEncoder::extend(ALLOCATE_RESPONSE, req.payload, req.response_buffer);

        message.append::<XorRelayedAddress>(SocketAddr::new(xor_relayed_ip, port));
        message.append::<XorMappedAddress>(req.state.id.source);
        message.append::<Lifetime>(lifetime);
        message.append::<Software>(&req.state.software);
        message.flush(Some(&password)).ok()?;
    }

    req.state.manager.remember_allocate_reply(
        &req.state.id,
        req.payload.transaction_id(),
        req.response_buffer,
    );

    Some(RouteResult {
        method: Some(ALLOCATE_RESPONSE),
        relay: None,
    })
}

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
/// NOTE: A server need not do anything special to implement idempotency of
/// CreatePermission requests over UDP using the "stateless stack approach".
/// Retransmitted CreatePermission requests will simply refresh the
/// permissions.
async fn create_permission<T>(
    req: Request<'_, '_, T, Message<'_>>,
    username: &str,
    password: Password,
) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let peers = req.payload.get_all::<XorPeerAddress>().collect::<Vec<_>>();
    if peers.is_empty() {
        return reject_signed(req, ErrorType::BadRequest, &password);
    }

    // 403, not 443: Firefox drops the whole TURN server on any other error.
    if !peers.iter().all(|it| req.verify_ip(it)) {
        return reject_signed(req, ErrorType::Forbidden, &password);
    }

    if let Err(e) = req.state.manager.create_permission(&req.state.id, &peers) {
        return reject_signed(req, e.into(), &password);
    }

    let ports = peers.iter().map(SocketAddr::port).collect::<Vec<_>>();

    req.state
        .handler
        .on_create_permission(&req.state.id, username, &ports);

    {
        MessageEncoder::extend(CREATE_PERMISSION_RESPONSE, req.payload, req.response_buffer)
            .flush(Some(&password))
            .ok()?;
    }

    Some(RouteResult {
        method: Some(CREATE_PERMISSION_RESPONSE),
        relay: None,
    })
}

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
async fn channel_bind<T>(
    req: Request<'_, '_, T, Message<'_>>,
    username: &str,
    password: Password,
) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let Some(peer) = req.payload.get::<XorPeerAddress>() else {
        return reject_signed(req, ErrorType::BadRequest, &password);
    };

    if !req.verify_ip(&peer) {
        return reject_signed(req, ErrorType::Forbidden, &password);
    }

    let Some(number) = req.payload.get::<ChannelNumber>() else {
        return reject_signed(req, ErrorType::BadRequest, &password);
    };

    // RFC 5766 allows up to 0x7FFE and RFC 8656 up to 0x4FFF; accept the wider range for older clients.
    if !(0x4000..=0x7FFF).contains(&number) {
        return reject_signed(req, ErrorType::BadRequest, &password);
    }

    if let Err(e) = req.state.manager.bind_channel(&req.state.id, peer, number) {
        return reject_signed(req, e.into(), &password);
    }

    req.state
        .handler
        .on_channel_bind(&req.state.id, username, number);

    {
        MessageEncoder::extend(CHANNEL_BIND_RESPONSE, req.payload, req.response_buffer)
            .flush(Some(&password))
            .ok()?;
    }

    Some(RouteResult {
        method: Some(CHANNEL_BIND_RESPONSE),
        relay: None,
    })
}

/// When the server receives a Send indication, it processes as per
/// [Section 5](https://tools.ietf.org/html/rfc8656#section-5) plus
/// the specific rules mentioned here.
///
/// The message is first checked for validity.  The Send indication MUST
/// contain both an XOR-PEER-ADDRESS attribute and a DATA attribute.  If
/// one of these attributes is missing or invalid, then the message is
/// discarded.  Note that the DATA attribute is allowed to contain zero
/// bytes of data.
///
/// The Send indication may also contain the DONT-FRAGMENT attribute.  If
/// the server is unable to set the DF bit on outgoing UDP datagrams when
/// this attribute is present, then the server acts as if the DONT-
/// FRAGMENT attribute is an unknown comprehension-required attribute
/// (and thus the Send indication is discarded).
///
/// The server also checks that there is a permission installed for the
/// IP address contained in the XOR-PEER-ADDRESS attribute.  If no such
/// permission exists, the message is discarded.  Note that a Send
/// indication never causes the server to refresh the permission.
///
/// The server MAY impose restrictions on the IP address and port values
/// allowed in the XOR-PEER-ADDRESS attribute; if a value is not allowed,
/// the server silently discards the Send indication.
///
/// If everything is OK, then the server forms a UDP datagram as follows:
///
/// * the source transport address is the relayed transport address of the
///   allocation, where the allocation is determined by the 5-tuple on which the
///   Send indication arrived;
///
/// * the destination transport address is taken from the XOR-PEER-ADDRESS
///   attribute;
///
/// * the data following the UDP header is the contents of the value field of
///   the DATA attribute.
///
/// The handling of the DONT-FRAGMENT attribute (if present), is
/// described in Sections [14](https://tools.ietf.org/html/rfc8656#section-14)
/// and [15](https://tools.ietf.org/html/rfc8656#section-15).
///
/// The resulting UDP datagram is then sent to the peer.
#[rustfmt::skip]
fn indication<T>(req: Request<'_, '_, T, Message<'_>>) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    // Indications cannot carry an error, so unknown attributes drop them (RFC 8489 §6.3.2).
    if !req.payload.unknown_attributes().is_empty() {
        return None;
    }

    let peer = req.payload.get::<XorPeerAddress>()?;
    let data = req.payload.get::<Data>()?;

    if !req.verify_ip(&peer) {
        return None;
    }

    let relay = req.state.manager.relay(&req.state.id, peer)?;
    forward(relay, data, req.response_buffer)
}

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
/// * If the "desired lifetime" is zero, then the request succeeds and the
///   allocation is deleted.
///
/// * If the "desired lifetime" is non-zero, then the request succeeds and the
///   allocation's time-to-expiry is set to the "desired lifetime".
///
/// If the request succeeds, then the server sends a success response
/// containing:
///
/// * A LIFETIME attribute containing the current value of the time-to-expiry
///   timer.
///
/// NOTE: A server need not do anything special to implement
/// idempotency of Refresh requests over UDP using the "stateless
/// stack approach".  Retransmitted Refresh requests with a non-
/// zero "desired lifetime" will simply refresh the allocation.  A
/// retransmitted Refresh request with a zero "desired lifetime"
/// will cause a 437 (Allocation Mismatch) response if the
/// allocation has already been deleted, but the client will treat
/// this as equivalent to a success response (see below).
async fn refresh<T>(
    req: Request<'_, '_, T, Message<'_>>,
    username: &str,
    password: Password,
) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let Some(lifetime) = req
        .state
        .manager
        .refresh_allocation(&req.state.id, req.payload.get::<Lifetime>())
    else {
        return reject_signed(req, ErrorType::AllocationMismatch, &password);
    };

    req.state
        .handler
        .on_refresh(&req.state.id, username, lifetime);

    {
        let mut message =
            MessageEncoder::extend(REFRESH_RESPONSE, req.payload, req.response_buffer);

        message.append::<Lifetime>(lifetime);
        message.flush(Some(&password)).ok()?;
    }

    Some(RouteResult {
        method: Some(REFRESH_RESPONSE),
        relay: None,
    })
}

/// If the ChannelData message is received on a channel that is not bound
/// to any peer, then the message is silently discarded.
///
/// On the client, it is RECOMMENDED that the client discard the
/// ChannelData message if the client believes there is no active
/// permission towards the peer.  On the server, the receipt of a
/// ChannelData message MUST NOT refresh either the channel binding or
/// the permission towards the peer.
///
/// On the server, if no errors are detected, the server relays the
/// application data to the peer by forming a UDP datagram as follows:
///
/// * the source transport address is the relayed transport address of the
///   allocation, where the allocation is determined by the 5-tuple on which the
///   ChannelData message arrived;
///
/// * the destination transport address is the transport address to which the
///   channel is bound;
///
/// * the data following the UDP header is the contents of the data field of the
///   ChannelData message.
///
/// The resulting UDP datagram is then sent to the peer.  Note that if
/// the Length field in the ChannelData message is 0, then there will be
/// no data in the UDP datagram, but the UDP datagram is still formed and
/// sent [(Section 4.1 of [RFC6263])](https://tools.ietf.org/html/rfc6263#section-4.1).
fn channel_data<T>(req: Request<'_, '_, T, ChannelData<'_>>) -> Option<RouteResult>
where
    T: ServiceHandler,
{
    let relay = req
        .state
        .manager
        .relay_channel(&req.state.id, req.payload.number())?;

    forward(relay, req.payload.bytes(), req.response_buffer)
}

// Data reaches the receiving allocation on its channel to the sender, else as a Data indication.
fn forward(relay: Relay, data: &[u8], buffer: &mut BytesMut) -> Option<RouteResult> {
    if let Some(channel) = relay.channel {
        ChannelData::new(channel, data).encode(buffer);

        return Some(RouteResult {
            method: None,
            relay: Some(relay.peer),
        });
    }

    let transaction_id: [u8; 12] = rand::random();

    {
        let mut message = MessageEncoder::new(DATA_INDICATION, &transaction_id, buffer);

        message.append::<XorPeerAddress>(relay.source);
        message.append::<Data>(data);
        message.flush(None).ok()?;
    }

    // The 16-bit length would wrap and put the receiver's TCP stream out of step.
    if buffer.len() - 20 > u16::MAX as usize {
        return None;
    }

    Some(RouteResult {
        method: Some(DATA_INDICATION),
        relay: Some(relay.peer),
    })
}

impl From<BindError> for ErrorType {
    fn from(error: BindError) -> Self {
        match error {
            BindError::NoAllocation => ErrorType::AllocationMismatch,
            BindError::Conflict => ErrorType::BadRequest,
        }
    }
}
