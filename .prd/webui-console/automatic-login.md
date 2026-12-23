# Approval and return to Accounts

Status: in-progress · automatic return for every provider except Claude · Claude is connected by hand with a one-time code · 2026-12-23

## Contract

The automatic contract applies to Codex, Grok, Gemini and OpenRouter. It does not
apply to Claude. The provider rejected Claude's hosted return address on 2026-12-18,
so an operator connects Claude by hand with a [one-time code](#claude-manual-code-and-validation).
The manual flow never counts as automatic return.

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
- Claude shows a one-time code on its own page. The operator pastes that code into
  the console. The remote picker lists Claude under **수동 연결** and says that
  automatic return is not supported. Remote `provider=claude,flow=browser` returns
  HTTP 422 (`unsupported`) before helper launch or any job replacement. Do not add a
  clipboard reader, native-app handoff, server-side browser or proxied provider page,
  and never ask the operator to edit a URL. The earlier
  [native handoff](islands-login.md) remains superseded. Local and native login are
  unchanged.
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
3. Device approval or a matched HTTPS return wakes the waiting request. Claude has
   no waiting request. The operator's paste sends one `login/code` request.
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

## Claude manual code and validation

`login/start {provider:claude,flow:code}` → `remote-login.start` sets
`https://platform.claude.com/oauth/code/callback` as the return address → the reply
carries `authorize_url` → its `state` stays in the drawer → the popup opens Claude →
Claude shows `code#state` → the operator pastes it into the drawer → `claudeCode`
compares the pasted state with this attempt → `login/code {state,code}` → the server
compares the state again → the helper exchanges the code → fresh grant check →
registration → receipt → roster readback.

- The page clears the field on every input. It sends nothing when the state belongs
  to another login or the text is not a code.
- The page does not read the clipboard. It has no paste listener outside the field.
- One paste sends one `login/code` request. If the reply is lost, the page asks
  `login/status` for the receipt and does not send the code again by itself. If the
  server never received the code, the field opens again for the operator.
- Cancel and expiry end the attempt. A late code is refused.

`provider=claude,flow=browser` → authenticated control validation →
`remote-login.start` → HTTP 422 `unsupported`, before looking up or replacing
an existing job, generating state, or launching a helper. Existing pending Gemini,
Codex and Grok attempts remain usable even if the rejected request asks for replacement.

For supported hosted providers, callbacks still reject duplicate code/state and
credential-bearing fields, fragments, state mismatch, other sessions and replay.
Provider GET cannot register; role revocation or cancellation before commit prevents
saving. The existing eight-job cap, five-minute approval deadline, matched-return
25-second grace, 15-second commit and 30-second receipt remain bounded.
`/api/islands-login/*` returns 410; normal Islands `/llmux/*` remains independent.

`claude-login.browser.mjs` checks the manual Claude login: the picker label, one popup,
one `login/start` with `flow=code`, the visible field, a refused code from another login,
and cancellation with nothing registered. Unit tests cover the accepted code, the lost
reply and the clipboard and paste limits. Shared successful callbacks use a **Gemini fixture**.
The test runs actual `server.mjs` HTTP and callback HTML/CSP with synthetic SSO,
daemon and provider/helper. The mock provider navigates to its configured return
after approval. Normal, COOP-isolated, popup-blocked and cancelled Gemini attempts retain
their security checks. No driver action occurs after approval. Unit/HTTP tests
separately cover the typed 422, no helper launch, preservation of pending jobs,
role revocation, cross-session return, replay, denial and callback deadline grace.

On 2026-12-18 the actual provider rejected the configured Claude hosted callback
with “is not supported by client.” The prior claim that the consent page established
HTTPS-return support was incorrect. The shared client/scopes/PKCE core is not evidence
of redirect registration. This observation concerns the existing subscription client
and configured hosted flow. Simulated successful returns do not establish live
provider acceptance, token exchange or enrollment. Automatic return for Claude is not
available. #388 shipped the manual flow. #390 replaced it with an automatic return, and
#391 then disabled Claude. The manual flow is back because the provider rejected the
automatic return.
