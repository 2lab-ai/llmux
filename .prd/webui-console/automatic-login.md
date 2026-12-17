# Automatic subscription return

Status: implemented · 2026-12-17

## Contract

One click on **구독 추가** shows the providers directly. Choosing a provider
starts sign-in immediately. Approval updates the original account dashboard
without copying a callback, refreshing the page or re-entering a key.
Do not display a provider password form or an embedded proxy browser.
Use the provider's own login page. Never forward an authorization code to
an unverified origin, print one, or store one in browser storage.

## Journeys and checks

1. An administrator or account manager starts a single attempt from the
   existing subscription editor. The server checks SSO, CSRF and current
   grant revision. Members cannot start or poll it. Administrators alone
   see API-key options.
2. Device approval for Codex or Grok uses a public verification URL and
   one-time code. Only the helper knows the device secret. A device code
   is entered at the provider. The server handles the return automatically.
   Codex follows the official [device login flow](https://github.com/openai/codex/blob/main/codex-rs/login/src/device_code_auth.rs).
3. Claude opens its hosted authorization page. The provider displays
   **Copy code** on completion. Consume the one-time code only when its
   state matches the current attempt. Permit a single clipboard read on
   return only with explicit consent. Also support an ordinary paste
   gesture with no form submission. Never watch or retain the clipboard.
   Standalone local WebUI keeps its daemon-run flow. The separate native
   Islands account menu and its issued-key permissions stay unchanged.
4. OpenRouter and a configured Gemini web client return to HTTPS. The browser route
   strips query data, checks the initiating session and unpredictable
   return identifier (Google state or OpenRouter path), and never redirects the provider code into SSO.
5. An HTTPS return only marks the attempt ready. The original dashboard polls
   with its own session. Only that session can commit after an independent
   permission check. Preserve short-lived completion receipts, re-read
   the roster before showing success, and show the resulting pool.
6. Test a stale tab, cross-session and cross-role isolation, revocation
   during authorization, denied or duplicate callbacks, helper failure,
   popup blocking, clipboard denial, and a successful automatic readback.
   Use simulated providers for writes. Verify production without enrolling
   an account or changing any grants.
