# Claude login through the existing Islands app

Status: in-progress · 2026-12-18

## Acceptance and scope

From the existing Accounts screen, choose Claude. The existing Islands app receives the same subscription OAuth loopback return it already supports. Approval is the last user input: the sign-in popup closes, the initiating Accounts screen reloads, and the verified account appears exactly once. No code copy, paste, clipboard read, second save, or new receiver application is part of this path. The existing Islands app needs the matching update and must be present on the browser device. This dependency is visible before starting. Ordinary Islands login and model-only key permissions are unchanged.

This uses the existing Claude subscription client and user:inference scope. Sign in with Claude identity-only grants and paid API enrollment are different flows and are not evidence about this client. A hosted HTTPS redirect has not been validated. Reusing the working native loopback transport avoids depending on an unverified provider redirect.

## Reused components

- Swift RemoteCallbackReceiver reserves loopback IPv4/IPv6 and validates the provider state, port and callback path.
- Rust auth::remote::Challenge and auth::oauth own PKCE, token exchange and identity lookup. cli::login::claude_account builds the same subscription record as CLI/TUI/Islands.
- The WebUI helper owns tokens and uses the private daemon registration socket. The authenticated initiating WebUI session owns final authorization, commit and receipt recovery.
- The Accounts editor owns its script-created sign-in popup and existing verified-row refresh.

## Vertical trace

0. **Client surface.** Choosing Claude creates a popup within the click gesture. The authenticated WebUI starts flow=islands, launches a bounded llmux-islands URL, then waits for the receiver. The native app displays the destination before attaching unless it matches the already configured remote connection. This consent precedes provider approval. The native app never opens a second provider tab. Once the receiver is ready, the original WebUI navigates its popup to the validated authorize URL. An external-app-blocked launch exposes a retry action before approval.
1. **API entry.** Existing POST /api/control/login/start and /status require the web session, role and CSRF token. The narrow /api/islands-login/{attach,ready,complete,status,cancel} POST endpoints accept only a per-attempt capability; they do not accept cookies or ordinary API keys as authority, do not enable CORS, reject browser Origin headers and never proxy arbitrary methods or paths.
2. **Input.** Start accepts provider=claude and flow=islands. The server constructs its configured HTTPS origin. The URI is llmux-islands://web-login?origin=<origin>&ticket=<random>. Native URI parsing rejects unexpected scheme, host, path, fields, duplicates, credentials, query/fragment in origin, malformed or oversized values. Native HTTP uses fixed paths, bounded JSON responses and no redirects. Attach accepts exactly ticket and a loopback port in 49152..65535. Ready accepts token after the native receive continuation is armed. Complete accepts exactly token and the validated callback. Cancel accepts exactly ticket before attachment or token afterward; status accepts token only.
3. **Layer flow.** Web request.actor/sessionId/role/revision -> pending job with independent web state and native ticket -> native receiver.port -> attach.port -> helper LLMUX_WEBUI_CALLBACK_PORT -> Challenge::start Claude redirect http://localhost:<port>/callback. Ticket is consumed once; a separate random native token scopes subsequent calls. Helper.authorize_url -> native exact provider/PKCE/state/port validation -> receive continuation installed -> native ready acknowledgment -> original WebUI may receive the authorize_url and navigate its popup. Attach alone never publishes the URL to the browser; ready is idempotent only for the same live attached job. Provider callback.code/state -> existing Swift validation -> native complete.callback -> job.callback -> fresh authenticated web status/CSRF/role/revision check -> helper Challenge::finish -> profile.accountUuid/email -> claude_account -> guarded daemon registration -> persisted identity-matched account -> receipt.account -> refreshed roster row. Native completion cannot exchange or save by itself.
4. **Side effects.** A short-lived listener exists only for this attempt. No provider token, existing API key or local control credential enters the browser or new native transport. Native only forwards the single-use callback. Registration uses existing read-merge-write identity dedup and preserves pool assignment. Successful callback serves a fixed no-store/CSP response that closes the script-created popup without reflecting code/state. It does not claim persistence; the WebUI receipt does that.
5. **Errors.** Missing Islands or external-app blocking stays in the pre-approval start step with an explicit retry/cancel. Invalid ticket/token, mismatched state/port/path, duplicate redemption, expired attempts, changed role/revision, other web sessions, and cancellation cannot save. Attach expires within 60 seconds; waiting for approval is bounded by five minutes. A validated callback may use the existing bounded exchange grace (up to 25 seconds), commit timeout (15 seconds), and receipt retention (30 seconds); no unapproved poll extends the approval deadline. Native polls its scoped status and releases its receiver when the original web attempt is cancelled or expires. Session loss or uncertain commit follows existing scoped receipt/error rules, without a second code exchange. Native cancellation and shutdown release ports/tasks. A rejected destination never opens a provider login.
6. **Output.** Start -> {ok,provider,flow,state,islands_url}. Native attach -> {token,authorize_url,expires_in}. Native status -> {pending:true}, or terminal 410. Native ready/complete/cancel -> {ok:true}. Web status -> pending with validated authorize_url when ready, then the existing {phase:done,account} receipt. Only this receipt plus the fresh roster is rendered as connected.
7. **Observability.** No capabilities, callback values, OAuth URLs, verifier, token or cookies in logs. Record synthetic and real-provider proofs separately. Start/cancel is not approval proof. Actual browser tests observe after approval without injecting callbacks or changing tabs to fake a return.

## Failure and focus contracts

Native complete acknowledges callback delivery, not account persistence. Once native sends complete, a lost response must not trigger cancel: the authenticated browser may already be exchanging or saving. Native stops its listener without declaring success; only the browser's existing receipt and fresh roster decide the result.

If a verified web poll observes a changed grant, it invalidates the job immediately. When session or role middleware rejects the request before the job handler, native cleanup may wait until the five-minute attempt deadline. No callback can bypass the final authenticated authorization check. Native status must not retain or replay the initiating browser's cookies.

Native destination confirmation occurs before provider approval. After the receiver is armed and ready is acknowledged, the app returns focus to the initiating browser without opening another provider tab. Verify the real browser and native focus sequence as well as the fixture contract; URL navigation alone is not evidence of automatic return.

## Files and validation

Native: AppDelegate, Info.plist, a bounded web-login coordinator/parser/transport, RemoteAuthorization response variant, and native tests; docs/llmux-islands.md.
Backend: webui/lib/remote-login.mjs, control-schema.mjs, control.mjs as needed, webui/server.mjs, auth/remote.rs and cli/webui_login.rs port input, targeted security/HTTP/helper tests; docs/web-dashboard.md and webui/README.md.
Frontend: subscription-model.js, subscription-login.js and associated browser/model tests. Existing @2lab.ai/ui editor components remain the UI foundation.

Required checks: RED on the baseline for missing bridge; existing WebUI tests; native parser/transport/receiver tests and build, including immediate callback after ready publication; Rust gate; synthetic browser approval-to-return with one registration, cancellation and popup-blocking cases; independent review; deployment integrity and role/route checks. Real subscription consent remains a separate explicitly identified verification step.
