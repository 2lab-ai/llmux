# Superseded WebUI-to-Islands login handoff

Status: superseded · 2026-12-18

The prior design launched the installed Islands app to receive Claude's loopback
callback. It did not meet the browser-only subscription workflow: the user asked
to reuse Islands' authentication implementation, not require the app as a receiver.

The current contract is [Approval and return to Accounts](automatic-login.md).
Claude is connected by hand in the WebUI with a one-time code. Automatic return is
not available, because the provider rejected the hosted return address on 2026-12-18.
Remote browser starts for Claude return 422 before a helper or job replacement. The
WebUI emits no native URI and starts no server-side browser. Old
`/api/islands-login/*` endpoints return 410, `flow=islands` is rejected, and the
server no longer issues native tickets or accepts callback-port overrides.

Native app handlers are retained for older WebUI compatibility. Ordinary local
and remote Islands account management is unchanged. Browser-only fixture results
and real provider exchange verification are recorded separately in the current
contract and [WebUI verification guide](../../webui/README.md#approval-and-automatic-return).
