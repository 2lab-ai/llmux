# Superseded WebUI-to-Islands login handoff

Status: superseded · 2026-12-18

The prior design launched the installed Islands app to receive Claude's loopback
callback. It did not meet the browser-only subscription workflow: the user asked
to reuse Islands' authentication implementation, not require the app as a receiver.

The current contract is [Approval and return to Accounts](automatic-login.md).
Claude hosted sign-in is currently unavailable: the existing subscription client
rejected the configured WebUI HTTPS return. The picker remains visible but disabled,
and remote browser starts return 422 before a helper or job replacement. No native
URI or server-browser alternative is emitted by the WebUI. Old
`/api/islands-login/*` endpoints return 410, `flow=islands` is rejected, and the
server no longer issues native tickets or accepts callback-port overrides.

Native app handlers are retained for older WebUI compatibility. Ordinary local
and remote Islands account management is unchanged. Browser-only fixture results
and real provider exchange verification are recorded separately in the current
contract and [WebUI verification guide](../../webui/README.md#approval-and-automatic-return).
