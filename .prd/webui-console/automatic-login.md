# Approval and return to Accounts

Status: in-progress · 2026-12-18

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
- Claude reuses Islands' existing Rust subscription OAuth client, scopes,
  PKCE, exchange, profile lookup and account construction. The helper receives
  the fixed `<PUBLIC_ORIGIN>/oauth/claude` HTTPS return. No installed app, native
  URI, loopback listener, clipboard or code-entry field is part of the WebUI
  flow. The earlier [native handoff](islands-login.md) is superseded. Legacy
  explicit code endpoints remain compatible but never count as automatic return.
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

## Claude field trace and validation

`provider=claude,flow=browser` → validated configured origin + `/oauth/claude`
→ helper `LLMUX_WEBUI_RETURN` → `Challenge::web` → existing subscription
`oauth::authorize_url` (client/scopes/state/PKCE) → provider GET code/state
→ exact route, initiating session, current role/revision and state check
→ pending callback only → authorized CSRF-checked status POST
→ `Challenge::finish` exchanges the same client/redirect/PKCE and resolves profile
→ `claude_account` → fresh current session/grant/daemon checks
→ private registration socket → persisted identity receipt → fresh roster and row focus.

No browser-provided redirect is accepted. Callbacks reject duplicate code/state and credential-bearing fields,
fragments, state mismatch, other sessions and replay. Provider GET
cannot register; role revocation or cancellation before commit prevents saving.
The existing eight-job cap, five-minute approval deadline, matched-return
25-second grace, 15-second commit and 30-second receipt remain bounded.
`/api/islands-login/*` returns 410; normal Islands `/llmux/*` remains independent.
The picker keeps the existing `@2lab.ai/ui` drawer and provider controls.

`claude-login.browser.mjs` runs actual `server.mjs` HTTP and callback HTML/CSP,
with synthetic SSO, daemon and provider/helper. The provider's approval form
navigates to the configured return itself. Chromium, WebKit and Firefox cover
normal, COOP-isolated, popup-blocked and cancelled attempts. No driver action
occurs after approval. Unit/HTTP tests separately cover role revocation,
cross-session return, replay, denial and callback deadline grace.

As of 2026-12-18, the live authorization page accepts the HTTPS return and shows
the same subscription client/scopes. Real approval, backend redirect, token
exchange and automatic registration remain unverified. Synthetic passing tests
cannot close that live verification gap.
