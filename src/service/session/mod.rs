pub mod ports;

use super::{
    ServiceHandler, Transport,
    session::ports::{PortAllocator, PortRange},
};

use crate::codec::{crypto::Password, message::attributes::PasswordAlgorithm};

use std::{
    net::{IpAddr, SocketAddr},
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, sleep},
    time::Duration,
};

use ahash::{HashMap, HashMapExt};
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use rand::{Rng, distr::Alphanumeric};

/// The identifier of the session.
///
/// Each session needs to be identified by a combination of three pieces of
/// information: the source address, and the transport protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Identifier {
    pub source: SocketAddr,
    pub external: SocketAddr,
    pub interface: SocketAddr,
    pub transport: Transport,
}

/// The default HashMap is created without allocating capacity. To improve
/// performance, the turn server needs to pre-allocate the available capacity.
///
/// So here the HashMap is rewrapped to allocate a large capacity (number of
/// ports that can be allocated) at the default creation time as well.
pub(crate) struct Table<K, V>(HashMap<K, V>);

impl<K, V> Default for Table<K, V> {
    fn default() -> Self {
        Self(HashMap::with_capacity(PortRange::default().size()))
    }
}

impl<K, V> AsRef<HashMap<K, V>> for Table<K, V> {
    fn as_ref(&self) -> &HashMap<K, V> {
        &self.0
    }
}

impl<K, V> Deref for Table<K, V> {
    type Target = HashMap<K, V>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<K, V> DerefMut for Table<K, V> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// The session lookup and port reverse lookup share one read-mostly lock. Relay routing needs
/// both on every ChannelData packet, so splitting them would double lock traffic.
#[derive(Default)]
struct SessionRegistry {
    sessions: Table<Identifier, Session>,
    ports: Table<u16, Identifier>,
}

/// A read-only view of the session registry for one identifier.
pub struct SessionRead<'a> {
    lock: RwLockReadGuard<'a, SessionRegistry>,
    key: Identifier,
}

impl SessionRead<'_> {
    pub fn get_ref(&self) -> Option<&Session> {
        self.lock.sessions.get(&self.key)
    }

    /// The session that currently owns an allocated relay port.
    pub fn port_owner(&self, port: u16) -> Option<&Identifier> {
        self.lock.ports.get(&port)
    }

    /// All relay ports currently assigned to sessions.
    pub fn ports(&self) -> impl Iterator<Item = (u16, &Identifier)> {
        self.lock.ports.iter().map(|(port, owner)| (*port, owner))
    }
}

/// A specially optimised timer.
///
/// This timer does not stack automatically and needs to be stacked externally
/// and manually.
///
/// ```
/// use turn_server::service::session::Timer;
///
/// let timer = Timer::default();
///
/// assert_eq!(timer.get(), 0);
/// assert_eq!(timer.add(), 1);
/// assert_eq!(timer.get(), 1);
/// ```
#[derive(Default)]
pub struct Timer(AtomicU64);

impl Timer {
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn add(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// Default session lifetime in seconds (10 minutes)
pub const DEFAULT_SESSION_LIFETIME: u64 = 600;

/// Nonce lifetime in seconds; requests with an older nonce get 438 (RFC 8489 §9.2.4).
pub const NONCE_LIFETIME: u64 = 3600;

/// Permission lifetime in seconds (RFC 8656 §9).
pub const PERMISSION_LIFETIME: u64 = 300;

/// Channel binding lifetime in seconds (RFC 8656 §12).
pub const CHANNEL_LIFETIME: u64 = 600;

/// The request's username differs from the one the allocation was created with (441).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrongCredentials;

/// How a request nonce relates to the current session challenge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonceStatus {
    Valid,
    Invalid,
    Stale,
}

/// Password information returned by the authentication read fast path.
pub(crate) struct CredentialLookup {
    pub password: Password,
    pub nonce: NonceStatus,
    /// The password came from an already authenticated session, so no write-back is needed.
    pub cached: bool,
}

/// Why a permission or channel binding was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindError {
    /// The session has no allocation (437).
    NoAllocation,
    /// The channel or the peer is already bound to something else (400).
    Conflict,
}

/// What an Allocate request gets on a 5-tuple that may already hold an allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllocateReplay {
    /// The 5-tuple holds no allocation: handle the request.
    Fresh,
    /// A retransmission of the request that made the allocation: answer with this response again.
    Retransmission(Vec<u8>),
    /// Any other Allocate on a held allocation (437).
    Mismatch,
}

#[derive(Debug)]
struct AllocateReply {
    transaction_id: Vec<u8>,
    response: Vec<u8>,
}

/// Why an allocation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocateError {
    /// The 5-tuple has no authenticated session.
    NoSession,
    /// The user or the client address already holds its quota of allocations (486).
    QuotaReached,
    /// No relay port is free.
    NoPorts,
}

/// Where data from one allocation goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Relay {
    /// The sender's relayed transport address, as the receiver sees it.
    pub source: SocketAddr,
    /// The receiver's channel bound to `source`; without one the data goes as a Data indication.
    pub channel: Option<u16>,
    /// The receiving session.
    pub peer: Identifier,
}

/// Longest allocation lifetime the server grants, in seconds (1 hour).
pub const MAX_SESSION_LIFETIME: u64 = 3600;

/// The lifetime granted for a requested one: at most `MAX_SESSION_LIFETIME`, and
/// never below `DEFAULT_SESSION_LIFETIME`. Zero (delete on Refresh) is the caller's
/// to handle.
///
/// ```
/// use turn_server::service::session::clamp_lifetime;
///
/// assert_eq!(clamp_lifetime(None), 600);
/// assert_eq!(clamp_lifetime(Some(30)), 600);
/// assert_eq!(clamp_lifetime(Some(1800)), 1800);
/// assert_eq!(clamp_lifetime(Some(u32::MAX)), 3600);
/// ```
pub fn clamp_lifetime(requested: Option<u32>) -> u32 {
    clamp_lifetime_within(requested, MAX_SESSION_LIFETIME as u32)
}

/// `clamp_lifetime` with the server's own maximum; a maximum below the default still grants
/// the default (RFC 8656 §7.2).
///
/// ```
/// use turn_server::service::session::clamp_lifetime_within;
///
/// assert_eq!(clamp_lifetime_within(Some(3600), 1200), 1200);
/// assert_eq!(clamp_lifetime_within(Some(900), 1200), 900);
/// assert_eq!(clamp_lifetime_within(Some(3600), 60), 600);
/// ```
pub fn clamp_lifetime_within(requested: Option<u32>, max: u32) -> u32 {
    requested
        .unwrap_or(DEFAULT_SESSION_LIFETIME as u32)
        .min(max)
        .max(DEFAULT_SESSION_LIFETIME as u32)
}

/// turn session information.
///
/// A user can have many sessions.
///
/// The default survival time for a session is 600 seconds.
#[derive(Debug, Clone)]
pub enum Session {
    New {
        nonce: String,
        nonce_expires: u64,
        /// The nonce the last rotation replaced: requests sent before it still arrive after it.
        previous_nonce: Option<String>,
        expires: u64,
    },
    Authenticated {
        nonce: String,
        nonce_expires: u64,
        previous_nonce: Option<String>,
        /// Authentication information for the session.
        ///
        /// Digest data is data that summarises usernames and passwords by means of
        /// long-term authentication.
        username: String,
        password: Password,
        /// Assignment information for the session.
        ///
        /// SessionManager are all bound to only one port and one channel.
        allocated_port: Option<u16>,
        /// The IP address of the relayed transport address given to the client, once allocated.
        relayed_ip: Option<IpAddr>,
        /// Permitted peer IP addresses and when each permission expires.
        permissions: HashMap<IpAddr, u64>,
        /// Bound channels: the peer transport address and when the binding expires.
        channels: HashMap</* channel */ u16, (SocketAddr, u64)>,
        expires: u64,
    },
}

impl Session {
    /// Get the nonce of the session.
    pub fn nonce(&self) -> &str {
        match self {
            Session::New { nonce, .. } | Session::Authenticated { nonce, .. } => nonce,
        }
    }

    /// Check if the session is a new session.
    pub fn is_new(&self) -> bool {
        matches!(self, Session::New { .. })
    }

    /// Check if the session is an authenticated session.
    pub fn is_authenticated(&self) -> bool {
        matches!(self, Session::Authenticated { .. })
    }
}

fn session_nonce_status(session: &Session, nonce: &str, now: u64) -> NonceStatus {
    match session {
        Session::New {
            nonce: current,
            nonce_expires,
            previous_nonce: previous,
            ..
        }
        | Session::Authenticated {
            nonce: current,
            nonce_expires,
            previous_nonce: previous,
            ..
        } => nonce_status(nonce, current, previous.as_deref(), *nonce_expires, now),
    }
}

fn nonce_status(
    nonce: &str,
    current: &str,
    previous: Option<&str>,
    expires: u64,
    now: u64,
) -> NonceStatus {
    if expires <= now {
        NonceStatus::Stale
    } else if nonce == current {
        NonceStatus::Valid
    } else if previous == Some(nonce) {
        // libwebrtc survives a 438 here but not a 401.
        NonceStatus::Stale
    } else {
        NonceStatus::Invalid
    }
}

pub struct SessionManagerOptions<T> {
    pub port_range: PortRange,
    pub handler: T,
}

pub struct SessionManager<T> {
    registry: RwLock<SessionRegistry>,
    port_allocator: Mutex<PortAllocator>,
    // The success response of each live allocation's Allocate, to answer its retransmissions.
    allocate_replies: Mutex<HashMap<Identifier, AllocateReply>>,
    timer: Timer,
    handler: T,
}

impl<T> SessionManager<T>
where
    T: ServiceHandler,
{
    pub fn new(options: SessionManagerOptions<T>) -> Arc<Self> {
        let this = Arc::new(Self {
            port_allocator: Mutex::new(PortAllocator::new(options.port_range)),
            allocate_replies: Mutex::new(HashMap::new()),
            registry: RwLock::new(SessionRegistry::default()),
            timer: Timer::default(),
            handler: options.handler,
        });

        // This is a background thread that silently handles expiring sessions and
        // cleans up session information when it expires.
        let this_ = Arc::downgrade(&this);
        thread::spawn(move || {
            let mut identifiers = Vec::with_capacity(255);

            while let Some(this) = this_.upgrade() {
                // The timer advances one second and gets the current time offset.
                let now = this.timer.add();

                // This is the part that deletes the session information.
                {
                    // Finds sessions that have expired.
                    {
                        this.registry
                            .read()
                            .sessions
                            .iter()
                            .filter(|(_, v)| match v {
                                Session::New { expires, .. }
                                | Session::Authenticated { expires, .. } => *expires <= now,
                            })
                            .for_each(|(k, _)| identifiers.push(*k));
                    }

                    // Delete the expired sessions.
                    if !identifiers.is_empty() {
                        this.remove_session(&identifiers);
                        identifiers.clear();
                    }
                }

                // Fixing a second tick.
                sleep(Duration::from_secs(1));
            }
        });

        this
    }

    fn remove_session(&self, identifiers: &[Identifier]) {
        let mut registry = self.registry.write();
        let mut port_allocator = self.port_allocator.lock();
        let mut allocate_replies = self.allocate_replies.lock();

        identifiers.iter().for_each(|k| {
            allocate_replies.remove(k);

            if let Some(Session::Authenticated {
                allocated_port,
                username,
                ..
            }) = registry.sessions.remove(k)
            {
                // Removes the session-bound port from the port binding table and
                // releases the port back into the allocation pool.
                if let Some(port) = allocated_port {
                    registry.ports.remove(&port);
                    port_allocator.deallocate(port);
                }

                // Notifies that the external session has been closed.
                self.handler.on_destroy(k, &username);
            }
        });
    }

    /// Get session for identifier.
    ///
    /// # Test
    ///
    /// ```
    /// use turn_server::service::session::*;
    /// use turn_server::service::*;
    /// use turn_server::codec::message::attributes::PasswordAlgorithm;
    /// use turn_server::codec::crypto::Password;
    /// use pollster::FutureExt;
    ///
    /// #[derive(Clone)]
    /// struct ServiceHandlerTest;
    ///
    /// impl ServiceHandler for ServiceHandlerTest {
    ///     async fn get_password(&self, id: &Identifier, username: &str, algorithm: PasswordAlgorithm) -> Option<Password> {
    ///         if username == "test" {
    ///             Some(turn_server::codec::crypto::generate_password(username, "test", "test", algorithm))
    ///         } else {
    ///             None
    ///         }
    ///     }
    /// }
    ///
    /// let identifier = Identifier {
    ///     source: "127.0.0.1:8080".parse().unwrap(),
    ///     external: "127.0.0.1:3478".parse().unwrap(),
    ///     interface: "127.0.0.1:3478".parse().unwrap(),
    ///     transport: Transport::Udp,
    /// };
    ///
    /// let digest = Password::Md5([
    ///     174, 238, 187, 253, 117, 209, 73, 157, 36, 56, 143, 91, 155, 16, 224,
    ///     239,
    /// ]);
    ///
    /// let sessions = SessionManager::new(SessionManagerOptions {
    ///     port_range: (49152..65535).into(),
    ///     handler: ServiceHandlerTest,
    /// });
    ///
    /// // get_session always creates a new session if it doesn't exist
    /// {
    ///     assert!(sessions.get_session(&identifier).get_ref().is_none());
    /// }
    ///
    /// // get_session always creates a new session if it doesn't exist
    /// {
    ///     let lock = sessions.get_session_or_default(&identifier);
    ///     let session = lock.get_ref().unwrap();
    ///     match session {
    ///         Session::New { .. } => {},
    ///         _ => panic!("Expected new session"),
    ///     }
    /// }
    ///
    /// sessions.get_password(&identifier, "test", PasswordAlgorithm::Md5).block_on();
    ///
    /// {
    ///     let lock = sessions.get_session(&identifier);
    ///     let session = lock.get_ref().unwrap();
    ///     match session {
    ///         Session::Authenticated { username, allocated_port, channels, .. } => {
    ///             assert_eq!(username, "test");
    ///             assert_eq!(allocated_port, &None);
    ///             assert_eq!(channels.len(), 0);
    ///         }
    ///         _ => panic!("Expected authenticated session"),
    ///     }
    /// }
    /// ```
    pub fn get_session_or_default(&self, key: &Identifier) -> SessionRead<'_> {
        {
            let lock = self.registry.read();

            if lock.sessions.contains_key(key) {
                return SessionRead { lock, key: *key };
            }
        }

        {
            self.registry
                .write()
                .sessions
                .entry(*key)
                .or_insert_with(|| Session::New {
                    // A random string of length 16.
                    nonce: generate_nonce(),
                    nonce_expires: self.timer.get() + NONCE_LIFETIME,
                    previous_nonce: None,
                    // Current time stacks for DEFAULT_SESSION_LIFETIME seconds.
                    expires: self.timer.get() + DEFAULT_SESSION_LIFETIME,
                });
        }

        SessionRead {
            lock: self.registry.read(),
            key: *key,
        }
    }

    pub fn get_session(&self, key: &Identifier) -> SessionRead<'_> {
        SessionRead {
            lock: self.registry.read(),
            key: *key,
        }
    }

    /// Get digest for identifier.
    ///
    /// # Test
    ///
    /// ```
    /// use turn_server::service::session::*;
    /// use turn_server::service::*;
    /// use turn_server::codec::message::attributes::PasswordAlgorithm;
    /// use turn_server::codec::crypto::Password;
    /// use pollster::FutureExt;
    ///
    /// #[derive(Clone)]
    /// struct ServiceHandlerTest;
    ///
    /// impl ServiceHandler for ServiceHandlerTest {
    ///     async fn get_password(&self, id: &Identifier, username: &str, algorithm: PasswordAlgorithm) -> Option<Password> {
    ///         if username == "test" {
    ///             Some(turn_server::codec::crypto::generate_password(username, "test", "test", algorithm))
    ///         } else {
    ///             None
    ///         }
    ///     }
    /// }
    ///
    /// let identifier = Identifier {
    ///     source: "127.0.0.1:8080".parse().unwrap(),
    ///     external: "127.0.0.1:3478".parse().unwrap(),
    ///     interface: "127.0.0.1:3478".parse().unwrap(),
    ///     transport: Transport::Udp,
    /// };
    ///
    /// let digest = Password::Md5([
    ///     174, 238, 187, 253, 117, 209, 73, 157, 36, 56, 143, 91, 155, 16, 224,
    ///     239,
    /// ]);
    ///
    /// let sessions = SessionManager::new(SessionManagerOptions {
    ///     port_range: (49152..65535).into(),
    ///     handler: ServiceHandlerTest,
    /// });
    ///
    /// // First call get_session to create a new session
    /// {
    ///     sessions.get_session(&identifier);
    /// }
    /// assert_eq!(pollster::block_on(sessions.get_password(&identifier, "test1", PasswordAlgorithm::Md5)), None);
    ///
    /// // Create a new session for the next test
    /// {
    ///     sessions.get_session(&identifier);
    /// }
    /// assert_eq!(sessions.get_password(&identifier, "test", PasswordAlgorithm::Md5).block_on(), Some(digest));
    ///
    /// // The third call should return cached digest
    /// assert_eq!(sessions.get_password(&identifier, "test", PasswordAlgorithm::Md5).block_on(), Some(digest));
    /// ```
    pub async fn get_password(
        &self,
        identifier: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Option<Password> {
        let password = self.password(identifier, username, algorithm).await?;
        self.authenticate(identifier, username, password).ok()?;

        Some(password)
    }

    /// Look up the password of `username` without changing any session state.
    pub async fn password(
        &self,
        identifier: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Option<Password> {
        if let Some(Session::Authenticated {
            username: current,
            password,
            ..
        }) = self.registry.read().sessions.get(identifier)
            && current == username
            && matches!(
                (password, algorithm),
                (Password::Md5(_), PasswordAlgorithm::Md5)
                    | (Password::Sha256(_), PasswordAlgorithm::Sha256)
            )
        {
            return Some(*password);
        }

        self.handler
            .get_password(identifier, username, algorithm)
            .await
    }

    /// Get credentials and nonce status with one registry read on the common cached path.
    pub(crate) async fn credential(
        &self,
        identifier: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
        nonce: &str,
    ) -> Option<CredentialLookup> {
        let status = {
            let registry = self.registry.read();
            let now = self.timer.get();

            if let Some(Session::Authenticated {
                username: current,
                password,
                nonce: expected,
                nonce_expires,
                previous_nonce,
                ..
            }) = registry.sessions.get(identifier)
                && current == username
                && matches!(
                    (password, algorithm),
                    (Password::Md5(_), PasswordAlgorithm::Md5)
                        | (Password::Sha256(_), PasswordAlgorithm::Sha256)
                )
            {
                return Some(CredentialLookup {
                    password: *password,
                    nonce: nonce_status(
                        nonce,
                        expected,
                        previous_nonce.as_deref(),
                        *nonce_expires,
                        now,
                    ),
                    cached: true,
                });
            }

            registry
                .sessions
                .get(identifier)
                .map_or(NonceStatus::Stale, |session| {
                    session_nonce_status(session, nonce, now)
                })
        };

        let password = self
            .handler
            .get_password(identifier, username, algorithm)
            .await?;

        Some(CredentialLookup {
            password,
            nonce: status,
            cached: false,
        })
    }

    /// The password of `username` in its RFC 8265 processed form, see
    /// `ServiceHandler::alternate_password`.
    pub async fn alternate_password(
        &self,
        identifier: &Identifier,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Option<Password> {
        self.handler
            .alternate_password(identifier, username, algorithm)
            .await
    }

    /// Record a request from `username` that passed its integrity check.
    ///
    /// Once allocated, the session only accepts the username it allocated with (RFC 8656 §5).
    pub fn authenticate(
        &self,
        identifier: &Identifier,
        username: &str,
        password: Password,
    ) -> Result<(), WrongCredentials> {
        {
            let lock = self.registry.read();

            match lock.sessions.get(identifier) {
                Some(Session::Authenticated {
                    username: current, ..
                }) if current == username => return Ok(()),
                Some(Session::Authenticated {
                    allocated_port: Some(_),
                    ..
                }) => return Err(WrongCredentials),
                _ => (),
            }
        }

        let mut lock = self.registry.write();
        let now = self.timer.get();
        match lock.sessions.get(identifier) {
            Some(Session::Authenticated {
                username: current, ..
            }) if current == username => return Ok(()),
            Some(Session::Authenticated {
                allocated_port: Some(_),
                ..
            }) => return Err(WrongCredentials),
            _ => (),
        }

        let (nonce, nonce_expires, previous_nonce) = match lock.sessions.remove(identifier) {
            Some(
                Session::New {
                    nonce,
                    nonce_expires,
                    previous_nonce,
                    ..
                }
                | Session::Authenticated {
                    nonce,
                    nonce_expires,
                    previous_nonce,
                    ..
                },
            ) => (nonce, nonce_expires, previous_nonce),
            None => (generate_nonce(), now + NONCE_LIFETIME, None),
        };

        lock.sessions.insert(
            *identifier,
            Session::Authenticated {
                permissions: HashMap::with_capacity(10),
                channels: HashMap::with_capacity(10),
                expires: now + DEFAULT_SESSION_LIFETIME,
                username: username.to_string(),
                allocated_port: None,
                relayed_ip: None,
                password,
                nonce,
                nonce_expires,
                previous_nonce,
            },
        );

        Ok(())
    }

    /// How `nonce` relates to the current session challenge, without taking a write lock.
    pub fn check_nonce(&self, identifier: &Identifier, nonce: &str) -> NonceStatus {
        let now = self.timer.get();
        self.registry
            .read()
            .sessions
            .get(identifier)
            .map_or(NonceStatus::Stale, |session| {
                session_nonce_status(session, nonce, now)
            })
    }

    /// Replace an expired nonce. The write lock is taken only after the caller has verified the
    /// message integrity and knows the nonce is stale.
    pub fn rotate_stale_nonce(&self, identifier: &Identifier) {
        let now = self.timer.get();
        let mut lock = self.registry.write();

        let Some(
            Session::New {
                nonce,
                nonce_expires,
                previous_nonce,
                ..
            }
            | Session::Authenticated {
                nonce,
                nonce_expires,
                previous_nonce,
                ..
            },
        ) = lock.sessions.get_mut(identifier)
        else {
            return;
        };

        if *nonce_expires <= now {
            *previous_nonce = Some(std::mem::replace(nonce, generate_nonce()));
            *nonce_expires = now + NONCE_LIFETIME;
        }
    }

    pub fn allocated(&self) -> usize {
        self.port_allocator.lock().len()
    }

    /// Whether the 5-tuple holds a live allocation.
    pub fn has_allocation(&self, identifier: &Identifier) -> bool {
        matches!(
            self.registry.read().sessions.get(identifier),
            Some(Session::Authenticated {
                allocated_port: Some(_),
                ..
            })
        )
    }

    /// Assign a port number to the session.
    ///
    /// # Test
    ///
    /// ```
    /// use turn_server::service::session::*;
    /// use turn_server::service::*;
    /// use turn_server::codec::message::attributes::PasswordAlgorithm;
    /// use turn_server::codec::crypto::Password;
    /// use pollster::FutureExt;
    ///
    /// #[derive(Clone)]
    /// struct ServiceHandlerTest;
    ///
    /// impl ServiceHandler for ServiceHandlerTest {
    ///     async fn get_password(&self, id: &Identifier, username: &str, algorithm: PasswordAlgorithm) -> Option<Password> {
    ///         if username == "test" {
    ///             Some(turn_server::codec::crypto::generate_password(username, "test", "test", algorithm))
    ///         } else {
    ///             None
    ///         }
    ///     }
    /// }
    ///
    /// let identifier = Identifier {
    ///     source: "127.0.0.1:8080".parse().unwrap(),
    ///     external: "127.0.0.1:3478".parse().unwrap(),
    ///     interface: "127.0.0.1:3478".parse().unwrap(),
    ///     transport: Transport::Udp,
    /// };
    ///
    /// let digest = Password::Md5([
    ///     174, 238, 187, 253, 117, 209, 73, 157, 36, 56, 143, 91, 155, 16, 224,
    ///     239,
    /// ]);
    ///
    /// let sessions = SessionManager::new(SessionManagerOptions {
    ///     port_range: (49152..65535).into(),
    ///     handler: ServiceHandlerTest,
    /// });
    ///
    /// sessions.get_password(&identifier, "test", PasswordAlgorithm::Md5).block_on();
    ///
    /// {
    ///     let lock = sessions.get_session(&identifier);
    ///     let session = lock.get_ref().unwrap();
    ///     match session {
    ///         Session::Authenticated { username, allocated_port, channels, .. } => {
    ///             assert_eq!(username, "test");
    ///             assert_eq!(allocated_port, &None);
    ///             assert_eq!(channels.len(), 0);
    ///         }
    ///         _ => panic!("Expected authenticated session"),
    ///     }
    /// }
    ///
    /// let port = sessions.allocate(&identifier, None).unwrap();
    /// {
    ///     let lock = sessions.get_session(&identifier);
    ///     let session = lock.get_ref().unwrap();
    ///     match session {
    ///         Session::Authenticated { username, allocated_port, channels, .. } => {
    ///             assert_eq!(username, "test");
    ///             assert_eq!(allocated_port, &Some(port));
    ///             assert_eq!(channels.len(), 0);
    ///         }
    ///         _ => panic!("Expected authenticated session"),
    ///     }
    /// }
    ///
    /// assert_eq!(sessions.allocate(&identifier, None), Some(port));
    /// ```
    pub fn allocate(&self, identifier: &Identifier, lifetime: Option<u32>) -> Option<u16> {
        self.try_allocate(identifier, lifetime).ok()
    }

    /// How to answer an Allocate request with this transaction ID (RFC 8656 §7.2): a
    /// retransmission of the request that made the allocation gets its response again.
    pub fn allocation_replay(
        &self,
        identifier: &Identifier,
        transaction_id: &[u8],
    ) -> AllocateReplay {
        if !self.has_allocation(identifier) {
            return AllocateReplay::Fresh;
        }

        match self.allocate_replies.lock().get(identifier) {
            Some(reply) if reply.transaction_id == transaction_id => {
                AllocateReplay::Retransmission(reply.response.clone())
            }
            _ => AllocateReplay::Mismatch,
        }
    }

    /// The relayed IP address of the allocation: `ip` the first time, the stored one after.
    ///
    /// Peers see relayed data coming from this address, so it must not change.
    pub fn relayed_ip(&self, identifier: &Identifier, ip: IpAddr) -> IpAddr {
        match self.registry.write().sessions.get_mut(identifier) {
            Some(Session::Authenticated { relayed_ip, .. }) => *relayed_ip.get_or_insert(ip),
            _ => ip,
        }
    }

    /// Keep the success `response` of the Allocate request with this transaction ID for as long
    /// as the allocation lives.
    pub fn remember_allocate_reply(
        &self,
        identifier: &Identifier,
        transaction_id: &[u8],
        response: &[u8],
    ) {
        // The read lock keeps the allocation from being removed, and its reply cleared, meanwhile.
        let registry = self.registry.read();

        if matches!(
            registry.sessions.get(identifier),
            Some(Session::Authenticated {
                allocated_port: Some(_),
                ..
            })
        ) {
            self.allocate_replies.lock().insert(
                *identifier,
                AllocateReply {
                    transaction_id: transaction_id.to_vec(),
                    response: response.to_vec(),
                },
            );
        }
    }

    /// Like `allocate`, but says why an allocation was refused.
    pub fn try_allocate(
        &self,
        identifier: &Identifier,
        lifetime: Option<u32>,
    ) -> Result<u16, AllocateError> {
        let mut registry = self.registry.write();

        let username = match registry.sessions.get(identifier) {
            // A re-allocation is not a new one for the quotas.
            Some(Session::Authenticated {
                allocated_port: Some(port),
                ..
            }) => return Ok(*port),
            Some(Session::Authenticated { username, .. }) => username.clone(),
            _ => return Err(AllocateError::NoSession),
        };

        // Counted by a scan, so only when a quota is set; allocating is rare next to relaying.
        let (per_user, per_ip) = (
            self.handler.max_allocations_per_user(),
            self.handler.max_allocations_per_ip(),
        );
        if per_user > 0 || per_ip > 0 {
            let (mut by_user, mut by_ip) = (0, 0);

            for (id, session) in registry.sessions.iter() {
                if let Session::Authenticated {
                    username: holder,
                    allocated_port: Some(_),
                    ..
                } = session
                {
                    by_user += (*holder == username) as usize;
                    by_ip += (id.source.ip() == identifier.source.ip()) as usize;
                }
            }

            if (per_user > 0 && by_user >= per_user) || (per_ip > 0 && by_ip >= per_ip) {
                return Err(AllocateError::QuotaReached);
            }
        }

        let Some(Session::Authenticated {
            allocated_port,
            expires,
            ..
        }) = registry.sessions.get_mut(identifier)
        else {
            return Err(AllocateError::NoSession);
        };

        // Records the port assigned to the current session and resets the alive time.
        let port = self
            .port_allocator
            .lock()
            .allocate(None)
            .ok_or(AllocateError::NoPorts)?;
        *allocated_port = Some(port);
        *expires =
            self.timer.get() + clamp_lifetime_within(lifetime, self.handler.max_lifetime()) as u64;

        registry.ports.insert(port, *identifier);
        Ok(port)
    }

    /// Install or refresh permissions for the IP addresses of `peers` (RFC 8656 §9).
    pub fn create_permission(
        &self,
        identifier: &Identifier,
        peers: &[SocketAddr],
    ) -> Result<(), BindError> {
        let now = self.timer.get();
        let mut registry = self.registry.write();

        let Some(Session::Authenticated {
            allocated_port: Some(_),
            permissions,
            ..
        }) = registry.sessions.get_mut(identifier)
        else {
            return Err(BindError::NoAllocation);
        };

        permissions.retain(|_, expires| *expires > now);

        for peer in peers {
            permissions.insert(peer.ip(), now + PERMISSION_LIFETIME);
        }

        Ok(())
    }

    /// Create or refresh a channel binding and the permission for its peer (RFC 8656 §12.2).
    pub fn bind_channel(
        &self,
        identifier: &Identifier,
        peer: SocketAddr,
        channel: u16,
    ) -> Result<(), BindError> {
        let now = self.timer.get();
        let mut registry = self.registry.write();

        let Some(Session::Authenticated {
            allocated_port: Some(_),
            permissions,
            channels,
            ..
        }) = registry.sessions.get_mut(identifier)
        else {
            return Err(BindError::NoAllocation);
        };

        channels.retain(|_, (_, expires)| *expires > now);

        // A channel and a peer may each be bound only to each other.
        if channels
            .iter()
            .any(|(number, (bound, _))| (*number == channel) != (*bound == peer))
        {
            return Err(BindError::Conflict);
        }

        channels.insert(channel, (peer, now + CHANNEL_LIFETIME));

        permissions.retain(|_, expires| *expires > now);
        permissions.insert(peer.ip(), now + PERMISSION_LIFETIME);

        Ok(())
    }

    /// Route data that `identifier` sends to `peer` in a Send indication (RFC 8656 §11.2).
    ///
    /// The sender needs a permission for the peer's IP address.
    pub fn relay(&self, identifier: &Identifier, peer: SocketAddr) -> Option<Relay> {
        let now = self.timer.get();
        let registry = self.registry.read();

        let Session::Authenticated {
            allocated_port,
            relayed_ip,
            permissions,
            ..
        } = registry.sessions.get(identifier)?
        else {
            return None;
        };

        if !permissions
            .get(&peer.ip())
            .is_some_and(|expires| *expires > now)
        {
            return None;
        }

        self.deliver(
            &registry,
            identifier,
            (*allocated_port)?,
            relayed_ip.unwrap_or(identifier.external.ip()),
            peer,
            now,
        )
    }

    /// Route ChannelData that `identifier` sends on `channel` (RFC 8656 §12.6).
    pub fn relay_channel(&self, identifier: &Identifier, channel: u16) -> Option<Relay> {
        let now = self.timer.get();
        let registry = self.registry.read();

        let Session::Authenticated {
            allocated_port,
            relayed_ip,
            channels,
            ..
        } = registry.sessions.get(identifier)?
        else {
            return None;
        };

        let (peer, expires) = channels.get(&channel)?;
        if *expires <= now {
            return None;
        }

        self.deliver(
            &registry,
            identifier,
            (*allocated_port)?,
            relayed_ip.unwrap_or(identifier.external.ip()),
            *peer,
            now,
        )
    }

    // Data arriving on the peer's relayed address (RFC 8656 §11.3): the receiving allocation
    // must permit the sender's relayed address, and uses its channel to the sender if it has one.
    fn deliver(
        &self,
        registry: &SessionRegistry,
        identifier: &Identifier,
        local_port: u16,
        source_ip: IpAddr,
        peer: SocketAddr,
        now: u64,
    ) -> Option<Relay> {
        let receiver = *registry.ports.get(&peer.port())?;
        if receiver == *identifier {
            return None;
        }

        let Session::Authenticated {
            permissions,
            channels,
            ..
        } = registry.sessions.get(&receiver)?
        else {
            return None;
        };

        // Data comes from the relayed address the sender was given, which may differ from the
        // address its connection reached the server on.
        let source = SocketAddr::new(source_ip, local_port);
        if !permissions
            .get(&source.ip())
            .is_some_and(|expires| *expires > now)
        {
            return None;
        }

        let channel = channels
            .iter()
            .find(|(_, (bound, expires))| *bound == source && *expires > now)
            .map(|(number, _)| *number);

        Some(Relay {
            source,
            channel,
            peer: receiver,
        })
    }

    /// Advance the session clock, for tests of lifetimes and expiry.
    #[doc(hidden)]
    pub fn advance_clock(&self, seconds: u64) {
        for _ in 0..seconds {
            self.timer.add();
        }
    }

    /// Refresh the session for identifier.
    ///
    /// # Test
    ///
    /// ```
    /// use turn_server::service::session::*;
    /// use turn_server::service::*;
    /// use turn_server::codec::message::attributes::PasswordAlgorithm;
    /// use turn_server::codec::crypto::Password;
    /// use pollster::FutureExt;
    ///
    /// #[derive(Clone)]
    /// struct ServiceHandlerTest;
    ///
    /// impl ServiceHandler for ServiceHandlerTest {
    ///     async fn get_password(&self, id: &Identifier, username: &str, algorithm: PasswordAlgorithm) -> Option<Password> {
    ///         if username == "test" {
    ///             Some(turn_server::codec::crypto::generate_password(username, "test", "test", algorithm))
    ///         } else {
    ///             None
    ///         }
    ///     }
    /// }
    ///
    /// let identifier = Identifier {
    ///     source: "127.0.0.1:8080".parse().unwrap(),
    ///     external: "127.0.0.1:3478".parse().unwrap(),
    ///     interface: "127.0.0.1:3478".parse().unwrap(),
    ///     transport: Transport::Udp,
    /// };
    ///
    /// let digest = Password::Md5([
    ///     174, 238, 187, 253, 117, 209, 73, 157, 36, 56, 143, 91, 155, 16, 224,
    ///     239,
    /// ]);
    ///
    /// let sessions = SessionManager::new(SessionManagerOptions {
    ///     port_range: (49152..65535).into(),
    ///     handler: ServiceHandlerTest,
    /// });
    ///
    /// // get_session always creates a new session if it doesn't exist
    /// {
    ///     let lock = sessions.get_session_or_default(&identifier);
    ///     let session = lock.get_ref().unwrap();
    ///     match session {
    ///         Session::New { .. } => {},
    ///         _ => panic!("Expected new session"),
    ///     }
    /// }
    ///
    /// sessions.get_password(&identifier, "test", PasswordAlgorithm::Md5).block_on();
    ///
    /// {
    ///     let lock = sessions.get_session(&identifier);
    ///     let expires = match lock.get_ref().unwrap() {
    ///         Session::Authenticated { expires, .. } => *expires,
    ///         _ => panic!("Expected authenticated session"),
    ///     };
    ///
    ///     assert!(expires == 600 || expires == 601 || expires == 602);
    /// }
    ///
    /// assert!(sessions.refresh(&identifier, 0));
    ///
    /// // After refresh with lifetime 0, session should be removed
    /// {
    ///     assert!(sessions.get_session(&identifier).get_ref().is_none());
    /// }
    /// ```
    pub fn refresh(&self, identifier: &Identifier, lifetime: u32) -> bool {
        if lifetime > 3600 {
            return false;
        }

        if lifetime == 0 {
            self.remove_session(&[*identifier]);
        } else if let Some(Session::Authenticated { expires, .. }) =
            self.registry.write().sessions.get_mut(identifier)
        {
            *expires = self.timer.get() + lifetime as u64;
        } else {
            return false;
        }

        true
    }

    /// Refresh the allocation of the 5-tuple, returning the lifetime granted: `None` for
    /// no allocation, `Some(0)` once a requested zero has deleted it.
    pub fn refresh_allocation(
        &self,
        identifier: &Identifier,
        requested: Option<u32>,
    ) -> Option<u32> {
        {
            let mut registry = self.registry.write();

            let Some(Session::Authenticated {
                allocated_port: Some(_),
                expires,
                ..
            }) = registry.sessions.get_mut(identifier)
            else {
                return None;
            };

            if requested != Some(0) {
                let lifetime = clamp_lifetime_within(requested, self.handler.max_lifetime());
                *expires = self.timer.get() + lifetime as u64;

                return Some(lifetime);
            }
        }

        self.remove_session(&[*identifier]);

        Some(0)
    }
}

/// Generate a cryptographically random nonce for STUN/TURN authentication.
///
/// The nonce is a critical security component in STUN/TURN's long-term credential
/// mechanism (RFC 5389). It serves multiple purposes:
/// - Prevents replay attacks by ensuring each authentication is unique
/// - Acts as a server-issued challenge in the digest authentication flow
/// - Binds authentication attempts to specific sessions
///
/// This implementation generates a 16-character alphanumeric string using a
/// cryptographically secure random number generator. The length is chosen to
/// provide sufficient entropy (approximately 95 bits) to make brute-force
/// attacks computationally infeasible while remaining well under the RFC's
/// 128-character limit.
///
/// # Returns
/// A random 16-character string containing alphanumeric characters [a-zA-Z0-9].
///
/// # Security
/// Uses `rand::rng()` which provides cryptographic-quality randomness suitable
/// for security-sensitive operations. See RFC 7616 Section 5.4 for additional
/// guidance on nonce value selection.
fn generate_nonce() -> String {
    // The nonce cookie: "obMatJos2" and the security features with "Password algorithms" set
    // (RFC 8489 §9.2).
    let mut nonce = String::from(NONCE_COOKIE);
    nonce.extend(
        rand::rng()
            .sample_iter(&Alphanumeric)
            .take(16)
            .map(char::from),
    );
    nonce
}

/// The nonce prefix announcing PASSWORD-ALGORITHMS support (RFC 8489 §9.2, §18.1).
pub const NONCE_COOKIE: &str = "obMatJos2gAAA";

#[cfg(test)]
mod auth_tests {
    use super::*;
    use crate::codec::crypto::generate_password;
    use pollster::block_on;

    #[derive(Clone)]
    struct Handler;

    impl ServiceHandler for Handler {
        async fn get_password(
            &self,
            _: &Identifier,
            username: &str,
            algorithm: PasswordAlgorithm,
        ) -> Option<Password> {
            Some(generate_password(username, "pass", "realm", algorithm))
        }
    }

    fn manager() -> Arc<SessionManager<Handler>> {
        SessionManager::new(SessionManagerOptions {
            port_range: (49152..65535).into(),
            handler: Handler,
        })
    }

    fn identifier() -> Identifier {
        let server = "127.0.0.1:3478".parse().unwrap();

        Identifier {
            source: "127.0.0.1:6000".parse().unwrap(),
            external: server,
            interface: server,
            transport: Transport::Udp,
        }
    }

    #[test]
    fn cached_authentication_never_needs_a_write_lock() {
        let manager = manager();
        let id = identifier();

        block_on(manager.get_password(&id, "user", PasswordAlgorithm::Md5)).unwrap();
        let nonce = manager
            .get_session(&id)
            .get_ref()
            .unwrap()
            .nonce()
            .to_string();

        // Holding a read guard would deadlock if any fast path tried to take the write lock.
        let registry = manager.registry.read();
        assert_eq!(manager.check_nonce(&id, &nonce), NonceStatus::Valid);

        let credential =
            block_on(manager.credential(&id, "user", PasswordAlgorithm::Md5, &nonce)).unwrap();
        assert!(credential.cached);
        assert!(
            manager
                .authenticate(&id, "user", credential.password)
                .is_ok()
        );

        drop(registry);
    }
}
