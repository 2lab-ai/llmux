# Approval and return to Accounts

Status: in-progress · Claude hosted flow contained, automatic enrollment unresolved · 2026-12-18

## Contract

After a provider approves a connection, an operator should see the same
Accounts page with the new subscription exactly once. No copying, clipboard
access, return click, manual window close, reload or second save qualifies
as automatic return. Check each provider separately. In tests the operator's
last input is approval. Never have the driver switch tabs, insert a callback,
or supply a code after approval to make an automatic-return test pass.

## Provider boundaries

- Codex and Grok use the provider's device approval. A provider may request
  a user code *before* approval. The helper keeps the device secret. If the
  browser isolates the provider into a new browsing context group, closing
  that window from the dashboard may be unavailable. Never infer an account
  change from a popup closing or a page regaining focus.
- A configured Google web client and OpenRouter can return to the console's
  own HTTPS address. OpenRouter mints an API key and requires an administrator.
- Claude stays visible but unavailable in the remote picker. The existing
  subscription client rejected the configured hosted return. Remote
  `provider=claude,flow=browser` returns HTTP 422 (`unsupported`) before helper
  launch or any job replacement. No popup, spinner, success message, code-entry,
  native-app or server-browser alternative is offered. The earlier
  [native handoff](islands-login.md) remains superseded. Local/native login and
  explicit legacy code APIs remain compatible; neither counts as automatic WebUI enrollment.
- No provider page is embedded or proxied. Never access a provider's DOM,
  credentials, clipboard or cookies. Do not install a separate receiver.

## Browser and server trace

0. An administrator or account manager opens the existing subscription
   editor. Choosing an available service reserves one sign-in window in
   the click gesture. The current editor owns it until cancellation,
   failure, or the matching receipt. A blocked popup has a retry action.
1. The operator's tab starts and waits on the existing same-origin,
   CSRF-checked login endpoints. Members cannot call them.
2. Each request names one known provider or a scoped attempt. An optional
   bounded status wait is permitted only on supported server-owned flows.
3. Device approval or a matched HTTPS return wakes the waiting request.
   No callback is a write by itself. The client cannot invent readiness.
4. Recheck the actor, grant revision and daemon guard before registration.
   Check permission separately before minting a key. Reject stale, duplicate,
   cancelled, mismatched or expired confirmations.
5. The helper uses the private registration socket and verifies persistence.
   Receipt recovery is scoped to the initiating browser, with no second write.
6. Return focus to Accounts where supported. Reveal the verified row in
   the roster and offer optional pool assignment. Confirmation must not
   require dismissing a success dialog.
7. Exercise blocked windows, cancellation, delayed and duplicate replies,
   revoked roles and prior attempts. Record actual approval and simulated
   provider results separately. Live subscription consent is a separate explicitly authorized verification step.

## Claude containment and validation

`provider=claude,flow=browser` → authenticated control validation →
`remote-login.start` → HTTP 422 `unsupported`, before looking up or replacing
an existing job, generating state, or launching a helper. The remote picker
uses the blocked method and the existing `@2lab.ai/ui` drawer/provider controls.
An unavailable selection cannot reserve a popup, send a start/status request,
show progress or claim a connected account. Existing pending Gemini, Codex and
Grok attempts remain usable even if the rejected request asks for replacement.

For supported hosted providers, callbacks still reject duplicate code/state and
credential-bearing fields, fragments, state mismatch, other sessions and replay.
Provider GET cannot register; role revocation or cancellation before commit prevents
saving. The existing eight-job cap, five-minute approval deadline, matched-return
25-second grace, 15-second commit and 30-second receipt remain bounded.
`/api/islands-login/*` returns 410; normal Islands `/llmux/*` remains independent.

`claude-login.browser.mjs` checks unavailable Claude, no popup/request/poll/registration,
and selectable Codex/Grok/Gemini. Shared successful callbacks now use a **Gemini fixture**.
The test runs actual `server.mjs` HTTP and callback HTML/CSP with synthetic SSO,
daemon and provider/helper. The mock provider navigates to its configured return
after approval. Normal, COOP-isolated, popup-blocked and cancelled attempts retain
their security checks. No driver action occurs after approval. Unit/HTTP tests
separately cover the typed 422, no helper launch, preservation of pending jobs,
role revocation, cross-session return, replay, denial and callback deadline grace.

On 2026-12-18 the actual provider rejected the configured Claude hosted callback
with “is not supported by client.” The prior claim that the consent page established
HTTPS-return support was incorrect. The shared client/scopes/PKCE core is not evidence
of redirect registration. This observation concerns the existing subscription client
and configured hosted flow. Simulated successful returns do not establish live
provider acceptance, token exchange or enrollment. The change contains the defect;
automatic Claude WebUI enrollment is still unresolved.
