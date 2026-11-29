# Porting notes (work in progress)

Status: core port written and compiling; 92 unit tests and 13 integration tests pass.
Java reference: notification-service v1.1.1 = origin/master 239ad03.

## Decisions
- Messaging: AMQP 1.0 (`fe2o3-amqp`) on the Artemis default acceptor 61616 (it speaks
  CORE,AMQP,STOMP,...). Verified: `modified{delivery-failed}` gives the same 1/2/4/8 s
  redelivery and DLQ as a JMS rollback; AMQP-sent emails reach core JMS consumers as TextMessage
  with `_awesome_`.
- Schema: Java's Flyway V1 script byte for byte, with Flyway-compatible `flyway_schema_history`
  (checksum 1835388372 matches). Each image starts on the other's database (verified).
- Secrets: Spring `Encryptors.delux` compatible AES-GCM (verified across images).

## Parity run 1 (feed, local outbox)
108/115 steps identical; schema and Flyway history identical. Fixed since: OPTIONS Allow order,
`/actuator/info` (404 in Java), decimal-only hosts, ECS nested log layout. Not re-run yet.

## Deliberate differences
- Distroless image has no bash: Compose healthcheck must become
  `["CMD", "/notification-service-rs", "healthcheck"]` (awesome-localstack change at adoption).
- No JVM/Hikari/Tomcat metrics; `/v3/api-docs.yaml` layout differs (JSON identical).
- Broker mode keeps exact decimals (Java's listener uses the default mapper; to confirm).

## Left to do
Re-run parity (feed and MODE=broker), remaining integration tests (deliveries, inboxes, emails,
poller, import, tokens, broker), CI workflow, e2e suites on a disposable stack, final notes.
