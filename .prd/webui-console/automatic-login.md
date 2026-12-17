# Approval and return to Accounts

Status: in-progress · 2026-12-17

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
- Claude's current shared-host grant ends on a provider page that displays
  a code. This is a manual fallback. It does not meet automatic return.
  [Sign in with Claude](https://platform.claude.com/docs/en/manage-claude/oauth-apps/sign-in-with-claude)
  identifies a person and does not grant inference on their subscription.
  [Linked billing](https://platform.claude.com/docs/en/manage-claude/oauth-apps/linked-billing)
  covers organizations with API billing. Never turn a subscription request
  into a billable API enrollment. Local desktop login and native Islands
  can receive their loopback callbacks on the device running the browser.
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
   provider results separately. Never use a live subscription as test data.
