---
title: HTTP API
description: The single remote gateway, service-local OpenAPI, authentication, and compatibility conventions
updated: 2026-07-14
---

# HTTP API

AetherEdge runs six HTTP services, but remote applications have one network
boundary: `aether-api` on port 6005. This page describes the gateway, its
service-local contracts, and the security conventions that apply across it.

> Each service-generated OpenAPI document is the source of truth for its
> paths, parameters, request and response schemas, status codes, media types,
> and operation-specific security requirements. `aether-api` is the sole
> Swagger UI owner: it presents all six documents through fixed gateway paths.

## Built-in documentation

| Service | Default boundary | Loopback source document | Gateway Swagger document |
|---|---|---|---|
| `aether-io` | loopback | `http://127.0.0.1:6001/openapi.json` | `http://<edge-host>:6005/openapi/io.json` |
| `aether-automation` | loopback | `http://127.0.0.1:6002/openapi.json` | `http://<edge-host>:6005/openapi/automation.json` |
| `aether-history` | loopback | `http://127.0.0.1:6004/openapi.json` | `http://<edge-host>:6005/openapi/history.json` |
| `aether-api` | remote gateway | — | `http://<edge-host>:6005/openapi/gateway.json` |
| `aether-uplink` | loopback | `http://127.0.0.1:6006/openapi.json` | `http://<edge-host>:6005/openapi/uplink.json` |
| `aether-alarm` | loopback | `http://127.0.0.1:6007/openapi.json` | `http://<edge-host>:6005/openapi/alarm.json` |

Swagger is opt-in only through `aether-api`'s `swagger-ui` Cargo feature. To
include the single gateway UI in an installer build, use:

```bash
./scripts/build-installer.sh <version> <arch> -s rust --enable-swagger
```

When enabled, `http://<edge-host>:6005/docs` offers a document selector for
the gateway and all five loopback services. The gateway re-bases service paths
onto its authenticated `/api/v1/<service>` namespace so Swagger "Try it out"
never targets a loopback port. The gateway documents are public routes, but
protected operations still require their declared credentials. Enable the UI
only on a trusted commissioning or development network.

## Exposure boundary

Only `aether-api` is a remote-facing service. Its authenticated application
gateway exposes five fixed namespaces and forwards them only to configured
loopback services:

| Remote namespace | Service-local owner |
|---|---|
| `/api/v1/io/*` | `aether-io` |
| `/api/v1/automation/*` | `aether-automation` |
| `/api/v1/history/*` | `aether-history` |
| `/api/v1/uplink/*` | `aether-uplink` |
| `/api/v1/alarm/*` | `aether-alarm` |

The target is selected by the namespace, never by caller input. Startup
validation accepts only explicit loopback HTTP origins. The gateway preserves
the original signed Bearer token and the small set of documented command and
conditional-request headers; it discards caller-supplied actor headers and
sanitizes upstream transport errors. The direct service ports remain internal
and must not be published from the device.

Generated applications and downstream product interfaces use the corresponding
gateway-prefixed path on port 6005. Gateway-proxied OpenAPI preserves each
service's operation schemas and security declarations while re-basing only the
supported paths onto that fixed namespace. This does not make a service-local
port a supported client interface. A missing operation still has to be added
through the owning application boundary rather than invented by a UI, attached
directly to SHM, or implemented as a storage write.

Loopback is a deployment boundary, not an identity credential. IO channel
commissioning plus selected automation and alarm commands authenticate at the
operation boundary, but many other local management routes in io, history,
uplink, automation, and alarm still rely on host isolation. Do not infer that a
direct service port is safe to expose because some of its operations declare a
Bearer scheme.

The current full channel-configuration query can include protocol parameters
and per-channel logging configuration. It remains compatibility debt pending a
redacted, authenticated application query capability. Keep the io port on
loopback and do not proxy that response to an untrusted client.

## Authentication model

`aether-api` protects its management routes with a signed access JWT. REST
clients send it only in the standard header:

```http
Authorization: Bearer <access-token>
```

Login, refresh-token lifecycle endpoints, service health, and—when compiled
in—the documentation routes form the public transport surface described by
the gateway OpenAPI document. Public registration is disabled unless explicitly
enabled. The required `JWT_SECRET_KEY` must contain at least 32 bytes and must
be managed outside source control.

The gateway WebSocket is also authenticated. Its documented `?token=...`
fallback is accepted only for an actual WebSocket upgrade; REST query-string
tokens are rejected. WebSocket control writes are not supported.

Each subscription update carries `values`, `ts`, and `quality`, keyed by point
id. `quality` is `good` while the sample is newer than
`SHM_WRITER_STALE_AFTER_MS` (30 s by default) and `uncertain` once it is not.
A channel that stops responding leaves its last value in place, so `values`
alone cannot distinguish a live reading from a frozen one — grade every point
by its `quality` before acting on the number.

Every governed mutation is recorded before it is reported as complete, and each
service answers for its own trail at `GET /api/audit/events` — reachable
through the gateway as `/io/api/audit/events` and
`/automation/api/audit/events`. Filter by `request_id`, `actor_id`,
`capability`, `outcome` (`rejected`, `attempted`, `succeeded`, `failed`),
`since_ms`, and `until_ms`; page with `limit` (clamped to 1000) and `offset`.
Events come back newest first, and `total` counts every match rather than the
returned page. Rejected commands are recorded too, so a refused attempt is
visible rather than absent. An unrecognised `outcome` is a 400 rather than an
ignored filter, because silently widening an audit query answers a different
question from the one asked.

Every access token carries a required `scope` claim listing the permissions it
may exercise. The role remains the ceiling and the scope selects within it, so
a scope never grants authority the role lacks. A token without the claim is
refused rather than treated as fully privileged.

The gateway's own management routes each need one named permission. Holding
some other command permission does not open them:

- `gateway.administer` (Admin only) covers the user directory and user
  changes, token statistics and cleanup, everything under `/api/v1/config`
  (check, export, import, upgrade, service restart), host network changes, log
  administration under `/api/admin`, `POST /api/v1/broadcast`, and changing a
  role or activation state through `PUT /api/v1/auth/me`;
- `gateway.operate` (Admin and Engineer) covers editing and resetting the
  homepage points.

Login issues both to an Admin and `gateway.operate` to an Engineer. A token
narrowed to, say, `uplink.message.publish` can do that and nothing on these
routes. Treat `gateway.administer` as full authority over the host: its holder
can import configuration, install an upgrade, and change any account's role.

The scope narrows commands, not reads. Any valid token, whatever its scope, can
read through the gateway, including service configuration and the audit trail.

The gateway requires an access JWT before forwarding any namespace request, and
forwards a mutation to io, automation, or alarm only for a token that holds at
least one permission those services enforce. The owning service then applies
operation-specific authorization:

- io channel create, update, delete, enable, and disable require an Admin or
  Engineer Bearer JWT with `io.channel.manage`;
- io channel templates (`POST /io/api/templates`,
  `POST /io/api/templates/from-channel/{channel_id}`, and `PUT` or `DELETE` on
  `/io/api/templates/{id}`), the per-channel log level
  (`PUT /io/api/channels/{id}/logging`), and `POST /io/api/routing/reload`
  require a Bearer JWT with `io.channel.manage` and `x-aether-confirmed: true`.
  io audits them under that capability. Each event names the operation and the
  template or channel it concerns, never the request body, and applying a
  template records the template id in the point change it makes;
- automation device actions accept a Bearer access JWT or the dedicated
  `AetherService <token>` uplink credential;
- automation rule management and manual execution require an Admin or Engineer
  Bearer JWT with the capability documented for the operation;
- alarm rule mutation and alert resolution require an Admin or Engineer Bearer
  JWT;
- `POST /alarm/call-data` replays every active alert to the uplink, so it is
  governed as an upstream publish: it requires `uplink.message.publish` and
  `x-aether-confirmed: true`, and alarm audits it under that capability. The
  gateway forwards it, like any change to alarm, only for a token that also
  holds a permission io, automation, or alarm enforces. The replay runs under
  one 20-second deadline. When the uplink does not accept every alert in that
  time it answers 502 with code `ALARM_REPLAY_INCOMPLETE` and the delivered
  count. A 502 without that code is the gateway's own: supply `x-request-id`
  and read the outcome from the audit trail before retrying;
- history configuration and storage changes (`PUT /history/config`,
  `PUT /history/storage`, `POST /history/storage/test`, and
  `POST /history/storage/reconnect`) require an Admin or Engineer Bearer JWT
  with `history.config.manage` and `x-aether-confirmed: true`;
- uplink configuration changes (`POST /uplink/mqtt/config`,
  `POST /uplink/mqtt/disconnect`, `POST /uplink/mqtt/reconnect`,
  `POST /uplink/certificate/upload`, and
  `DELETE /uplink/certificate/{cert_type}`) require an Admin or Engineer Bearer
  JWT with `uplink.config.manage` and `x-aether-confirmed: true`. The MQTT
  configuration also holds the forwarding filters and the internal service
  URLs the uplink calls with its own credential, so this permission decides
  what leaves the site. Those URLs (`alarm_url`, `automation_url`) must be
  origin-only `http` URLs on an explicit loopback port; any other value is
  refused with 400, and a stored value that is not is replaced by its default
  when the uplink starts;
- upstream publishes a caller triggers (`POST /uplink/alarm/broadcast`, which
  queues the supplied alarm message, and `POST /uplink/inst-sync`, which sends
  the instance list) require an Admin or Engineer Bearer JWT with
  `uplink.message.publish` and `x-aether-confirmed: true`;
- `aether-history` and `aether-uplink` have no command boundary of their own,
  so the gateway authorizes and audits the history and uplink changes above
  before it forwards them. Any other non-read route on those two services is
  treated the same way, under the service's configuration capability;
- forwarded identity headers and loopback reachability do not satisfy these
  protected command boundaries.

## Governed commands

Commands that can change channel configuration, device, rule, processing, or
alarm state declare their risk, permission, idempotency, confirmation, and
audit policy in OpenAPI. The application command boundary enforces those
declarations; the HTTP handler must not write SHM or storage directly.

For a protected mutation, follow the operation schema exactly. Depending on the
operation, explicit confirmation is carried as `x-aether-confirmed: true` or in
the request body. Supply `x-request-id` when documented so retries and audit
records share a stable correlation ID. Never assume that confirmation or
identity may be forwarded in an undeclared header.

An accepted governed command includes its `request_id` and audit outcome in the
response described by OpenAPI. If dispatch or persistence succeeded but the
terminal audit append failed, the operation is still accepted and its audit
state is marked incomplete and non-retryable. Retain the correlation ID and do
not automatically submit the command again. Failure to record the attempted
audit fails closed before dispatch.

A history or uplink change audited by the gateway keeps the service's response
body. The gateway adds the `x-request-id` it recorded, on refusals too, and
`x-aether-audit: recorded` or `incomplete` on a forwarded change. It answers
`503 COMMAND_AUDIT_UNAVAILABLE` without forwarding when the refusal or the
attempt cannot be recorded. The terminal record is written even if the caller
disconnects first. A `failed` event with `response_status=502;
upstream_outcome=unknown` means the forward broke in transit, so read the
service's configuration back before retrying. The audit detail names the
operation and the response status, never the request body, so storage
credentials, broker passwords, and certificate files stay out of the trail.
Where the services share one SQLite database, as the supported installations
do, read these events at `/api/v1/io/api/audit/events` with
`capability=history.config.manage`, `capability=uplink.config.manage`, or
`capability=uplink.message.publish`.

Device-command acceptance means the local command plane accepted the request;
it is not proof that physical equipment executed it. Use feedback telemetry for
closed-loop confirmation.

For channel commissioning, SQLite desired configuration and the active
protocol runtime are deliberately distinct. Existing-resource mutations may
proceed only with the required `x-aether-expected-revision` compare-and-set
guard obtained from the latest channel read. A missing revision is rejected
instead of being upgraded to the current database head. An
accepted response can report an activation-pending or degraded runtime
projection after desired state has committed; reconcile by `request_id` and
`resulting_revision` rather than automatically repeating the non-idempotent
mutation. The exact headers, receipt fields, and per-operation status codes are
defined by the I/O OpenAPI document.

Automation-rule mutation bodies likewise require `expected_revision` from the
latest rule query ETag or `x-aether-configuration-revision`. The service never
substitutes its current head for a caller that omitted the revision.

## Response compatibility

Most business handlers return the shared success envelope:

```json
{ "success": true, "data": { "...": "..." }, "metadata": { "...": "..." } }
```

`metadata` is omitted when empty. Health probes, service banners, WebSocket
upgrades, CSV exports, and strict Data Processing responses intentionally use
their own representations.

Error responses are still migrating and may use one of these compatibility
shapes:

- `{ "success": false, "error": { "code": 400, "message": "..." } }`;
- `{ "success": false, "message": "..." }`;
- the versioned Data Processing `{ "error": { "code": "...", ... } }` form;
- the flat `AetherError` mapping with `error_code`, `category`, and `retryable`.

Clients must treat the operation's OpenAPI status and response content type as
authoritative and tolerate the documented compatibility shape. Do not infer a
universal error schema from another service.

## Contributor contract

When a route, schema, security rule, response, or feature gate changes, update
the owning service's generated OpenAPI annotations and tests in the same change.
Remote examples must use the gateway-prefixed form while local contract tests
may use the owning loopback service. Do not add a second endpoint list to
Markdown. Run the six-service parity check:

```bash
./scripts/check-openapi-contracts.sh
```

This check verifies each service-owned OpenAPI contract and compiles the
single gateway Swagger UI. It also runs in the Rust CI workflow.
