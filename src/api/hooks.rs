use std::time::Duration;

use crate::{
    codec::{crypto::Password, message::attributes::PasswordAlgorithm},
    config::Config,
    service::session::Identifier,
};

use anyhow::{Result, anyhow};
use tokio::sync::{
    Mutex,
    mpsc::{Sender, channel},
};

use tonic::{Request, transport::Channel};

#[cfg(feature = "ssl")]
use tonic::transport::{Certificate, ClientTlsConfig};

use sdk::protos::{
    GetTurnPasswordRequest, TurnAllocatedEvent, TurnChannelBindEvent, TurnCreatePermissionEvent,
    TurnDestroyEvent, TurnRefreshEvent, turn_hooks_service_client::TurnHooksServiceClient,
};

impl Into<sdk::protos::Transport> for crate::service::Transport {
    fn into(self) -> sdk::protos::Transport {
        use sdk::protos::Transport;

        match self {
            Self::Udp => Transport::Udp,
            Self::Tcp => Transport::Tcp,
        }
    }
}

impl TryFrom<sdk::protos::Transport> for crate::service::Transport {
    type Error = anyhow::Error;

    fn try_from(value: sdk::protos::Transport) -> Result<Self, Self::Error> {
        use sdk::protos::Transport;

        match value {
            Transport::Udp => Ok(Self::Udp),
            Transport::Tcp => Ok(Self::Tcp),
            Transport::Unspecified => Err(anyhow!("transport is unspecified")),
        }
    }
}

impl Into<sdk::protos::PasswordAlgorithm> for crate::codec::message::attributes::PasswordAlgorithm {
    fn into(self) -> sdk::protos::PasswordAlgorithm {
        use sdk::protos::PasswordAlgorithm;

        match self {
            Self::Md5 => PasswordAlgorithm::Md5,
            Self::Sha256 => PasswordAlgorithm::Sha256,
        }
    }
}

impl Into<sdk::protos::Identifier> for Identifier {
    fn into(self) -> sdk::protos::Identifier {
        sdk::protos::Identifier {
            source: self.source.to_string(),
            external: self.external.to_string(),
            interface: self.interface.to_string(),
            transport: Into::<sdk::protos::Transport>::into(self.transport) as i32,
        }
    }
}

impl TryFrom<sdk::protos::Identifier> for crate::service::session::Identifier {
    type Error = anyhow::Error;

    fn try_from(value: sdk::protos::Identifier) -> Result<Self, Self::Error> {
        use crate::service::{Transport, session::Identifier};

        Ok(Identifier {
            source: value.source.parse()?,
            external: value.external.parse()?,
            interface: value.interface.parse()?,
            transport: Transport::try_from(sdk::protos::Transport::try_from(value.transport)?)?,
        })
    }
}

impl Into<sdk::protos::Interface> for &crate::service::InterfaceAddr {
    fn into(self) -> sdk::protos::Interface {
        sdk::protos::Interface {
            address: self.addr.to_string(),
            external: self.external.to_string(),
            transport: Into::<sdk::protos::Transport>::into(self.transport) as i32,
        }
    }
}

pub enum HooksEvent {
    Allocated(TurnAllocatedEvent),
    ChannelBind(TurnChannelBindEvent),
    CreatePermission(TurnCreatePermissionEvent),
    Refresh(TurnRefreshEvent),
    Destroy(TurnDestroyEvent),
}

struct RpcHooksServiceInner {
    event_channel: Sender<HooksEvent>,
    client: Mutex<TurnHooksServiceClient<Channel>>,
}

pub struct RpcHooksService(Option<RpcHooksServiceInner>);

impl RpcHooksService {
    pub async fn new(config: &Config) -> Result<Self> {
        if let Some(hooks) = &config.hooks {
            let (event_channel, mut rx) = channel(hooks.max_channel_size);
            let client = {
                let mut builder = Channel::builder(hooks.endpoint.as_str().try_into()?);

                builder = builder.timeout(Duration::from_secs(hooks.timeout as u64));

                #[cfg(feature = "ssl")]
                if let Some(ssl) = &hooks.ssl {
                    builder = builder.tls_config(
                        ClientTlsConfig::new()
                            .ca_certificate(Certificate::from_pem(ssl.certificate_chain.clone()))
                            .domain_name(hooks_domain(&hooks.endpoint)?),
                    )?;
                }

                TurnHooksServiceClient::new(
                    builder
                        .connect_timeout(Duration::from_secs(5))
                        .timeout(Duration::from_secs(1))
                        .connect_lazy(),
                )
            };

            {
                let mut client = client.clone();

                tokio::spawn(async move {
                    while let Some(event) = rx.recv().await {
                        if match event {
                            HooksEvent::Allocated(event) => {
                                client.on_allocated_event(Request::new(event)).await
                            }
                            HooksEvent::ChannelBind(event) => {
                                client.on_channel_bind_event(Request::new(event)).await
                            }
                            HooksEvent::CreatePermission(event) => {
                                client.on_create_permission_event(Request::new(event)).await
                            }
                            HooksEvent::Refresh(event) => {
                                client.on_refresh_event(Request::new(event)).await
                            }
                            HooksEvent::Destroy(event) => {
                                client.on_destroy_event(Request::new(event)).await
                            }
                        }
                        .is_err()
                        {
                            break;
                        }
                    }
                });
            }

            log::info!("create hooks client, endpoint={}", hooks.endpoint);

            Ok(Self(Some(RpcHooksServiceInner {
                client: Mutex::new(client),
                event_channel,
            })))
        } else {
            Ok(Self(None))
        }
    }

    pub fn send_event(&self, event: HooksEvent) {
        if let Some(inner) = &self.0
            && !inner.event_channel.is_closed()
            && let Err(e) = inner.event_channel.try_send(event)
        {
            log::error!("Failed to send event to hooks server: {}", e);
        }
    }

    pub async fn get_password(
        &self,
        id: &Identifier,
        realm: &str,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Option<Password> {
        match self.lookup_password(id, realm, username, algorithm).await {
            Lookup::Found(password) => Some(password),
            Lookup::Refused | Lookup::Failed => None,
        }
    }

    /// Like `get_password`, telling a refusal by the backend from a failed call.
    pub async fn lookup_password(
        &self,
        id: &Identifier,
        realm: &str,
        username: &str,
        algorithm: PasswordAlgorithm,
    ) -> Lookup {
        let Some(inner) = &self.0 else {
            return Lookup::Failed;
        };

        use sdk::protos::PasswordAlgorithm;

        let algorithm: PasswordAlgorithm = algorithm.into();

        let response = inner
            .client
            .lock()
            .await
            .get_password(Request::new(GetTurnPasswordRequest {
                id: Some(id.into()),
                realm: realm.to_string(),
                username: username.to_string(),
                algorithm: algorithm as i32,
            }))
            .await;

        let password = match response {
            Ok(it) => it.into_inner().password,
            Err(status) if is_refusal(status.code()) => return Lookup::Refused,
            Err(_) => return Lookup::Failed,
        };

        let password = match algorithm {
            PasswordAlgorithm::Md5 => password.try_into().ok().map(Password::Md5),
            PasswordAlgorithm::Sha256 => password.try_into().ok().map(Password::Sha256),
            PasswordAlgorithm::Unspecified => unreachable!(),
        };

        password.map_or(Lookup::Failed, Lookup::Found)
    }
}

/// What the hooks backend answered to a password lookup.
pub enum Lookup {
    Found(Password),
    /// The backend does not know the user, or refuses it.
    Refused,
    /// No answer about the user: the call failed, or the password was malformed.
    Failed,
}

// Only NOT_FOUND is about the user; UNAUTHENTICATED or PERMISSION_DENIED may as well mean this
// server's own access to the backend broke, which would then refuse everyone.
fn is_refusal(code: tonic::Code) -> bool {
    code == tonic::Code::NotFound
}

#[cfg(test)]
mod tests {
    use super::is_refusal;
    use tonic::Code;

    #[test]
    fn only_not_found_is_a_refusal() {
        assert!(is_refusal(Code::NotFound));

        for code in [
            Code::Unauthenticated,
            Code::PermissionDenied,
            Code::Unavailable,
            Code::DeadlineExceeded,
            Code::Internal,
            Code::Unknown,
            Code::Cancelled,
            Code::ResourceExhausted,
            Code::InvalidArgument,
        ] {
            assert!(!is_refusal(code), "{code:?}");
        }
    }
}

// The TLS server name of the hooks endpoint: its host, which must be a domain.
#[cfg(feature = "ssl")]
fn hooks_domain(endpoint: &str) -> Result<String> {
    endpoint
        .parse::<tonic::transport::Uri>()?
        .host()
        .filter(|host| host.parse::<std::net::IpAddr>().is_err() && !host.starts_with('['))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Invalid hooks server domain"))
}
