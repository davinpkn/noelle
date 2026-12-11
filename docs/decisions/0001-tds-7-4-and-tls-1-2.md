# ADR 0001 — Speak TDS 7.4, not TDS 8.0

- Status: accepted
- Date: 2026-10-23

## Context

The target client stack connects through `tedious@19.2.2`, which negotiates TDS **7.4**
(`0x74000004`) by default and pins `maxVersion: 'TLSv1.2'` in its TLS layer.
SQL Server 2022 supports both 7.4 and 8.0 (TLS-first, ALPN `tds/8.0`). The C#
reference simulator implements both.

TDS 8.0 is a different handshake: TLS starts before any TDS packet, so the
PRELOGIN exchange happens inside TLS. It is also not what the target client
negotiates.

## Decision

Implement **7.4 only**. Accept 7.1–7.3 clients and answer with a 7.4
`LOGINACK`, as SQL Server does. Pin TLS **1.2**.

## Consequences

- One handshake path, one framing quirk (PRELOGIN-wrapped TLS handshake), and
  one set of tests.
- TLS 1.2 avoids the post-handshake `NewSessionTicket` desync that TLS 1.3
  causes in the TDS 7.x framing window.
- Clients that require TDS 8.0 strict are rejected. If a client ever needs it,
  it is an additive code path, not a rewrite: detect TLS-first by the first
  wire byte and route to a strict session.
- Turning off TLS entirely is not supported for `ENCRYPT_ON`/`REQ` clients,
  but `ENCRYPT_OFF` and `ENCRYPT_NOT_SUP` sessions are accepted unencrypted for
  debugging. This is a deliberate divergence from SQL Server, which still
  TLS-wraps the login packet when encryption is off.
