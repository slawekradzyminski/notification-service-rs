//! `ActiveMQ` Artemis over AMQP 1.0. The Java service used the Artemis core protocol (JMS), which
//! has no Rust client; the broker's default acceptor on port 61616 also speaks AMQP, so the same
//! `SPRING_ARTEMIS_BROKER_URL`, user and password reach the same addresses and queues. What other
//! services observe is unchanged: the email consumer receives a JMS `TextMessage` with the
//! `_awesome_` type id, and a failed event delivery is redelivered and dead-lettered by the
//! broker's address settings exactly as a rolled-back JMS session was.

use std::time::Duration;

use fe2o3_amqp::connection::ConnectionHandle;
use fe2o3_amqp::sasl_profile::SaslProfile;
use fe2o3_amqp::session::SessionHandle;
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Header, Message, Outcome, Properties, Target,
};
use fe2o3_amqp::types::primitives::{Array, Symbol, Timestamp};
use fe2o3_amqp::{Connection, Sender, Session};
use tokio::sync::Mutex;

use crate::config::BrokerConfig;

pub const TYPE_ID_PROPERTY: &str = "_awesome_";
/// The type id the backend sends (its `EmailDto` class name); the consumer resolves it.
pub const EMAIL_TYPE_ID: &str = "com.awesome.testing.dto.email.EmailDto";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A broker failure (the large AMQP errors boxed, to keep futures small). The texts are the ones the failed-email reason (`JMSException: <text>`) and
/// the listener logs have always shown; the causes stay reachable through `source()`.
#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    #[error("timed out connecting to {url}")]
    ConnectTimeout { url: String },
    #[error("cannot connect to {url}: {source}")]
    Connect {
        url: String,
        source: Box<fe2o3_amqp::connection::OpenError>,
    },
    #[error("cannot open a session on {url}: {source}")]
    Session {
        url: String,
        source: Box<fe2o3_amqp::session::BeginError>,
    },
    #[error("cannot attach to queue {queue}: {source}")]
    AttachSender {
        queue: String,
        source: Box<fe2o3_amqp::link::SenderAttachError>,
    },
    #[error("cannot attach to {queue}: {source}")]
    AttachReceiver {
        queue: String,
        source: Box<fe2o3_amqp::link::ReceiverAttachError>,
    },
    #[error("no broker configured")]
    NotConfigured,
    #[error("no broker link")]
    NoLink,
    #[error("the broker did not accept the message: {0}")]
    NotAccepted(String),
    #[error("send failed: {0}")]
    Send(#[source] Box<fe2o3_amqp::link::SendError>),
    #[error("timed out waiting for the broker")]
    SendTimeout,
    #[error("receive failed: {0}")]
    Receive(#[source] Box<fe2o3_amqp::link::RecvError>),
    #[error("settlement failed: {0}")]
    Settle(#[source] Box<fe2o3_amqp::link::DispositionError>),
}

/// Opens a connection and a session to the broker.
///
/// # Errors
///
/// Connection, authentication or session failures.
pub async fn open(
    config: &BrokerConfig,
    container: &str,
) -> Result<(ConnectionHandle<()>, SessionHandle<()>), BrokerError> {
    let url = format!("amqp://{}:{}", config.host, config.port);
    let connecting = Connection::builder()
        .container_id(format!("{container}-{}", uuid::Uuid::new_v4()))
        .sasl_profile(SaslProfile::Plain {
            username: config.user.clone(),
            password: config.password.clone(),
        })
        .open(url.as_str());
    let mut connection = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
        .await
        .map_err(|_| BrokerError::ConnectTimeout { url: url.clone() })?
        .map_err(|source| BrokerError::Connect {
            url: url.clone(),
            source: Box::new(source),
        })?;
    let session = Session::begin(&mut connection)
        .await
        .map_err(|source| BrokerError::Session {
            url,
            source: Box::new(source),
        })?;
    Ok((connection, session))
}

struct Link {
    connection: ConnectionHandle<()>,
    session: SessionHandle<()>,
    sender: Sender,
}

/// The producer of the `email` queue: a connection opened on the first send and reopened after a
/// failure.
pub struct EmailProducer {
    config: BrokerConfig,
    destination: String,
    link: Mutex<Option<Link>>,
}

impl EmailProducer {
    pub fn new(config: BrokerConfig, destination: String) -> Self {
        Self {
            config,
            destination,
            link: Mutex::new(None),
        }
    }

    /// Sends one JSON text message and waits until the broker accepted it.
    ///
    /// # Errors
    ///
    /// The broker could not be reached or did not accept the message.
    pub async fn send(&self, body: String) -> Result<(), BrokerError> {
        let mut guard = self.link.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect().await?);
        }
        let Some(link) = guard.as_mut() else {
            return Err(BrokerError::NoLink);
        };
        let message = Message::builder()
            .header(Header {
                durable: true,
                ..Header::default()
            })
            .properties(
                // A message id and creation time, so JMS consumers see a JMSMessageID and a
                // JMSTimestamp as with the Java producer.
                Properties::builder()
                    .message_id(format!("ID:{}", uuid::Uuid::new_v4()))
                    .creation_time(Timestamp::from_milliseconds(
                        chrono::Utc::now().timestamp_millis(),
                    ))
                    .build(),
            )
            .application_properties(
                ApplicationProperties::builder()
                    .insert(TYPE_ID_PROPERTY, EMAIL_TYPE_ID)
                    .build(),
            )
            .value(body)
            .build();
        let result = tokio::time::timeout(CONNECT_TIMEOUT, link.sender.send(message)).await;
        let failure = match result {
            Ok(Ok(Outcome::Accepted(_))) => return Ok(()),
            Ok(Ok(other)) => BrokerError::NotAccepted(format!("{other:?}")),
            Ok(Err(e)) => BrokerError::Send(Box::new(e)),
            Err(_) => BrokerError::SendTimeout,
        };
        if let Some(mut broken) = guard.take() {
            let _ = broken.sender.close().await;
            let _ = broken.session.end().await;
            let _ = broken.connection.close().await;
        }
        Err(failure)
    }

    async fn connect(&self) -> Result<Link, BrokerError> {
        let (connection, mut session) = open(&self.config, "notification-service-email").await?;
        let target = Target::builder()
            .address(self.destination.clone())
            .capabilities(Array::from(vec![Symbol::from("queue")]))
            .build();
        let sender = Sender::builder()
            .name(format!("email-{}", uuid::Uuid::new_v4()))
            .target(target)
            .attach(&mut session)
            .await
            .map_err(|source| BrokerError::AttachSender {
                queue: self.destination.clone(),
                source: Box::new(source),
            })?;
        Ok(Link {
            connection,
            session,
            sender,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_broker_errors_keep_their_texts() {
        assert_eq!(
            BrokerError::ConnectTimeout {
                url: "amqp://activemq:61616".into()
            }
            .to_string(),
            "timed out connecting to amqp://activemq:61616"
        );
        assert_eq!(
            BrokerError::NotConfigured.to_string(),
            "no broker configured"
        );
        assert_eq!(BrokerError::NoLink.to_string(), "no broker link");
        assert_eq!(
            BrokerError::NotAccepted("Rejected".into()).to_string(),
            "the broker did not accept the message: Rejected"
        );
        assert_eq!(
            BrokerError::SendTimeout.to_string(),
            "timed out waiting for the broker"
        );
    }

    #[test]
    fn emails_carry_the_backends_type_id() {
        assert_eq!(TYPE_ID_PROPERTY, "_awesome_");
        assert_eq!(EMAIL_TYPE_ID, "com.awesome.testing.dto.email.EmailDto");
    }

    #[tokio::test]
    async fn an_unreachable_broker_fails_the_send() {
        // Port 1 on loopback refuses connections at once; nothing leaves the machine.
        let producer = EmailProducer::new(
            BrokerConfig {
                host: "127.0.0.1".into(),
                port: 1,
                user: "admin".into(),
                password: "admin".into(),
            },
            "email".into(),
        );
        let error = producer.send("{}".into()).await.unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("cannot connect to amqp://127.0.0.1:1: "),
            "{error}"
        );
    }
}
