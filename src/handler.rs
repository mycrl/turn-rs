use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "api")]
use std::{sync::Arc, time::Instant};

use crate::{
    codec::{
        crypto::{Password, generate_password, opaque_string, static_auth_secret},
        message::attributes::PasswordAlgorithm,
    },
    config::Config,
    control::Control,
    service::{ServiceHandler, session::Identifier},
    statistics::Statistics,
};

#[cfg(feature = "prometheus")]
use crate::{codec::message::attributes::error::ErrorType, service::AuthFailure};

#[cfg(feature = "api")]
use crate::{
    api::{HooksEvent, Lookup, RpcHooksService},
    lookup_guard::LookupGuard,
};

use anyhow::Result;
use tokio::sync::watch;

#[cfg(feature = "api")]
use sdk::protos::{
    TurnAllocatedEvent, TurnChannelBindEvent, TurnCreatePermissionEvent, TurnDestroyEvent,
    TurnRefreshEvent,
};

#[cfg(feature = "api")]
impl Into<sdk::protos::Identifier> for &Identifier {
    fn into(self) -> sdk::protos::Identifier {
        use crate::service::Transport;

        sdk::protos::Identifier {
            source: self.source.to_string(),
            external: self.external.to_string(),
            interface: self.interface.to_string(),
            transport: match self.transport {
                Transport::Udp => sdk::protos::Transport::Udp,
                Transport::Tcp => sdk::protos::Transport::Tcp,
            }
            .into(),
        }
    }
}

#[derive(Clone)]
pub struct Handler {
    config: Config,
    drain: watch::Receiver<bool>,
    #[cfg(any(feature = "api", feature = "prometheus"))]
    statistics: Statistics,
    #[cfg(feature = "api")]
    rpc: Arc<RpcHooksService>,
    #[cfg(feature = "api")]
    lookup_guard: Arc<LookupGuard>,
}

impl Handler {
    #[allow(unused_variables)]
    pub async fn new(config: Config, statistics: Statistics) -> Result<Self> {
        Ok(Self {
            drain: watch::channel(false).1,
            #[cfg(feature = "api")]
            rpc: RpcHooksService::new(&config).await?.into(),
            #[cfg(any(feature = "api", feature = "prometheus"))]
            statistics,
            #[cfg(feature = "api")]
            lookup_guard: LookupGuard::new(
                config.hooks.as_ref().map_or(0, |it| it.unknown_user_ttl),
                config.hooks.as_ref().map_or(0, |it| it.max_lookups_per_ip),
            )
            .into(),
            config,
        })
    }
}

impl Handler {
    /// Follow `control` to know when the server is draining.
    pub fn with_control(mut self, control: &Control) -> Self {
        self.drain = control.drain_receiver();
        self
    }
}

impl ServiceHandler for Handler {
    fn draining(&self) -> bool {
        *self.drain.borrow()
    }

    fn max_allocations_per_user(&self) -> usize {
        self.config.server.max_allocations_per_user
    }

    fn max_allocations_per_ip(&self) -> usize {
        self.config.server.max_allocations_per_ip
    }

    fn max_lifetime(&self) -> u32 {
        self.config.server.max_lifetime
    }

    #[cfg(feature = "prometheus")]
    fn on_auth_failure(&self, failure: AuthFailure) {
        crate::prometheus::METRICS
            .auth_failures
            .with_label_values(&[failure.as_str()])
            .inc();
    }

    #[cfg(feature = "prometheus")]
    fn on_error_response(&self, error: ErrorType) {
        // The STUN error code is the class in the high byte and the number in the low one.
        let value = error as u16;
        let code = (value >> 8) * 100 + (value & 0xff);

        crate::prometheus::METRICS
            .error_responses
            .with_label_values(&[&code.to_string()])
            .inc();
    }

    fn strict_allocate_mismatch(&self) -> bool {
        self.config.server.strict_allocate_mismatch
    }

    fn credentials_expired(&self, username: &str) -> bool {
        let auth = &self.config.auth;
        if !auth.static_auth_secret_expiry
            || auth.static_auth_secret.is_none()
            || auth.static_credentials.contains_key(username)
        {
            return false;
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|it| it.as_secs())
            .unwrap_or(0);

        rest_username_expired(username, now)
    }

    // Only a static password is plaintext here; REST secrets and hook answers are ready keys.
    async fn alternate_password(
        &self,
        _: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Option<Password> {
        let password = self.config.auth.static_credentials.get(username)?;
        let realm = &self.config.server.realm;

        if password.is_ascii() && realm.is_ascii() {
            return None;
        }

        let (password, realm) = (opaque_string(password), opaque_string(realm));

        Some(generate_password(username, &password, &realm, algorithm))
    }

    async fn get_password(
        &self,
        id: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Option<Password> {
        log::info!(
            "get password: address={:?}, interface={:?}, transport={:?}, username={:?}, algorithm={:?}",
            id.source,
            id.interface,
            id.transport,
            username,
            algorithm
        );

        // Match the static authentication information first.
        if let Some(password) = self.config.auth.static_credentials.get(username) {
            return Some(generate_password(
                username,
                password,
                &self.config.server.realm,
                algorithm,
            ));
        }

        // Try again to match the static authentication key.
        if let Some(secret) = &self.config.auth.static_auth_secret {
            return Some(static_auth_secret(
                username,
                secret,
                &self.config.server.realm,
                algorithm,
            ));
        }

        #[cfg(feature = "api")]
        if self.config.auth.enable_hooks_auth {
            if !self
                .lookup_guard
                .admit(id.source.ip(), username, algorithm, Instant::now())
            {
                return None;
            }

            return match self
                .rpc
                .lookup_password(id, &self.config.server.realm, username, algorithm)
                .await
            {
                Lookup::Found(password) => Some(password),
                Lookup::Refused => {
                    self.lookup_guard
                        .remember_unknown(username, algorithm, Instant::now());

                    None
                }
                Lookup::Failed => None,
            };
        }

        None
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
    fn on_allocated(&self, id: &Identifier, username: &str, port: u16) {
        log::info!(
            "allocate: address={:?}, interface={:?}, transport={:?}, username={:?}, port={}",
            id.source,
            id.interface,
            id.transport,
            username,
            port
        );

        // The allocation gauges read this table, so it is kept without `api` too.
        #[cfg(any(feature = "api", feature = "prometheus"))]
        self.statistics.register(*id);

        #[cfg(feature = "api")]
        {
            self.rpc
                .send_event(HooksEvent::Allocated(TurnAllocatedEvent {
                    id: Some(id.into()),
                    username: username.to_string(),
                    port: port as i32,
                }));
        }
    }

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
    /// CHANNEL-NUMBER attribute and the interface address in the XOR-PEER-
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
    fn on_channel_bind(&self, id: &Identifier, username: &str, channel: u16) {
        log::info!(
            "channel bind: address={:?}, interface={:?}, transport={:?}, username={:?}, channel={}",
            id.source,
            id.interface,
            id.transport,
            username,
            channel
        );

        #[cfg(feature = "api")]
        {
            self.rpc
                .send_event(HooksEvent::ChannelBind(TurnChannelBindEvent {
                    id: Some(id.into()),
                    username: username.to_string(),
                    channel: channel as i32,
                }));
        }
    }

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
    /// family that is not the same as that of a relayed interface address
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
    fn on_create_permission(&self, id: &Identifier, username: &str, ports: &[u16]) {
        log::info!(
            "create permission: address={:?}, interface={:?}, transport={:?}, username={:?}, ports={:?}",
            id.source,
            id.interface,
            id.transport,
            username,
            ports
        );

        #[cfg(feature = "api")]
        {
            self.rpc
                .send_event(HooksEvent::CreatePermission(TurnCreatePermissionEvent {
                    id: Some(id.into()),
                    username: username.to_string(),
                    ports: ports.iter().map(|p| *p as i32).collect(),
                }));
        }
    }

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
    fn on_refresh(&self, id: &Identifier, username: &str, lifetime: u32) {
        log::info!(
            "refresh: address={:?}, interface={:?}, transport={:?}, username={:?}, lifetime={}",
            id.source,
            id.interface,
            id.transport,
            username,
            lifetime
        );

        #[cfg(feature = "api")]
        {
            self.rpc.send_event(HooksEvent::Refresh(TurnRefreshEvent {
                id: Some(id.into()),
                username: username.to_string(),
                lifetime: lifetime as i32,
            }));
        }
    }

    /// session closed
    ///
    /// Triggered when the session leaves from the turn. Possible reasons: the
    /// session life cycle has expired, external active deletion, or active
    /// exit of the session.
    fn on_destroy(&self, id: &Identifier, username: &str) {
        log::info!(
            "closed: address={:?}, interface={:?}, transport={:?}, username={:?}",
            id.source,
            id.interface,
            id.transport,
            username
        );

        #[cfg(any(feature = "api", feature = "prometheus"))]
        self.statistics.unregister(id);

        #[cfg(feature = "api")]
        {
            self.rpc.send_event(HooksEvent::Destroy(TurnDestroyEvent {
                id: Some(id.into()),
                username: username.to_string(),
            }));
        }
    }
}

// TURN REST usernames are "<expiry unix time>[:<user>]"; anything else counts as expired.
fn rest_username_expired(username: &str, now: u64) -> bool {
    username
        .split(':')
        .next()
        .and_then(|it| it.parse::<u64>().ok())
        .is_none_or(|expiry| expiry <= now)
}

#[cfg(test)]
mod tests {
    use super::rest_username_expired;

    #[test]
    fn rest_username_expiry() {
        assert!(!rest_username_expired("1000:alice", 999));
        assert!(!rest_username_expired("1000", 999));
        assert!(rest_username_expired("1000:alice", 1000));
        assert!(rest_username_expired("alice", 0));
        assert!(rest_username_expired(":alice", 0));
    }
}
