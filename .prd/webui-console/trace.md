# Console contract and verification map
Status: shipped · implemented contract

Baseline b9515e8, 2026-12-16. Each test starts with the old behavior. These are the request, state and rendered response contracts.

## A · Sign-in and grants

0. Open a permitted path or sign in through the bridge. The client waits for GET /api/whoami before starting polls. Admin chooses an email and one web role, reads the scope, confirms and sees the resulting grant.
1. The SSO bridge and every API use the same resolver. GET /api/access and POST /api/access require administrator. In local mode allow only loopback peer and Host. A remote installation requires SSO.
2. Changes require trusted exact Origin, application/json, bounded body and session-bound X-LLMux-CSRF from whoami. Payload {email,role,revision}. role is member, account_manager or null for revoke.
3. Soma /auth/me → trusted admin check or exact pinned subject or verified Google email → role. A Slack token's email alone is informational. An explicit SSO roster requires a subject for each administrator. The service rechecks local grants after asynchronous preflight and before sending a change. Trim and lowercase email. Keep trusted bindings across role changes. Check current revision before atomic 0600 replacement of LLMUX_WEBUI_ACCESS_FILE outside public/. The daemon config remains untouched.
4. Current grants are read independently of any identity cache. Clear open private views on role loss. No automatic role issuance to client keys.
5. 401 no login, 403 ungranted or forbidden, 400 invalid input, 409 stale, 503 unavailable. No write on rejection. No role escalation via params, cookies or custom request headers.
6. whoami → {user,isAdmin,role,csrf,logout}. access → {revision,grants:[{email,role}]}. Return scoped data only. Show conflicts and reload stale lists before another save.
7. No secret or content logging. Tests include protected owner, role rejection, issuer errors, restart persistence, revocation and non-admin HEAD calls.

## A1 · Home and deep links

After the identity check, administrators and account managers land on the
subscription dashboard. Members and redacted previews open the task board.
The brand goes home. The Tasks tab has its own /tasks route. It opens the
kanban board by default. The list, filters and focused session survive Back
and reload. Legacy task URLs at /?layout=board and /?session=… stay usable.
For new visits to the account home, fetch only the permitted control view,
without waiting on activity history or exposing it to other roles.

## B · Tasks

0. Display work for the whole team. Administrators can open a row, page its requests and inspect individual responses. Back returns to the same filters. Members have a list with no request links.
1. GET /api/sessions for all authorized viewers. Admin only for /api/dashboard, /api/users, /api/session/**, /api/keys-usage, /api/raw, /api/raw-full and monitoring.
2. Bounded page size and query options. URL manipulation or ?anon never grants access.
3. Daemon activity and history → SessionIndex → admin projection or freshly assembled safe DTO. Non-admin rows carry opaque public work ID, generic title, safe display label, state, coarse source, times and aggregate counts. Never include arbitrary session labels, prompt-derived text, links, devices, paths, raw IDs, contact details, errors with text or the daemon document.
4. Caches stay internal. Poll only visible permitted surfaces. Discard superseded results on role/view change.
5. Deny before reading detail or calling the daemon. Distinguish an outage from an empty list.
6. A completed refresh preserves open filters and scroll. Test markers absent from every non-admin response even after an admin warmed the cache.

## C · Subscriptions and pools

0. Open 구독 → choose a subscription by stable ID. See provider, quota, reset and pool. Open assignment and choose public, dedicated user by key, or named pool. Review exact effect and confirm. Change a user's extra pools in order, or restore inheritance.
1. GET /api/control and POST /api/control/<fixed action>. Admin and account_manager. Use the same write requirements as A. Never derive a daemon route from a string the caller supplied.
2. Validate against a fresh roster. Only typed fields from the specified actions. Login state belongs to the initiating principal and session.
3. GET /llmux/dashboard + /llmux/keys + /llmux/status → allowlisted {accounts,keys,pools,default_pools,...}. Never include key material or request/history text in manager data. Use the credential type as provider. POST actions map to their identically named /llmux/… endpoints:
   - login/start {provider} → login/status by state → done/error or login/cancel. Use the daemon browser for local flows, disclose where the prompt opens. On a shared installation the remote helper owns authorization. Grok and Codex support device approval. Mention Gemini terms before opening a browser. Confirm the actual connected account. Never imply a new connection is private until assignment succeeds.
   - pause-account {account,paused} and remove-account {name,confirm:true} → daemon account mutation → config and live scheduler. Explain removed limits and assignment. Only an admin adds API keys. The daemon checks optional create-only, expected type and WebUI identity preconditions under the config write lock.
   - pools/assign {account,pool,until?}. Dedicated uses key:<id>, global is shared. Preserve pending reset status across reloads. A reset loan ends one hour before weekly reset and returns paused to shared. keys/pools {id,pools} distinguishes null, [] and ordered named pools. Key selection is separate from web access.
4. Invalidate stale readbacks. Preserve unrelated config and token rotations. Do not edit raw daemon JSON.
5. Unsupported action or role, stale targets, collision, invalid duration, missing confirmation and cancelled operations never report success. Report a partially completed flow accurately.
6. Require a valid operation acknowledgment and refetch. Display changed row and effective order. Test an account manager cannot switch, use credits, change settings or alter roles.
7. Only anonymous outcomes and counts in test reports.

## D · Administrator controls

0. Settings groups and search lead to actual controls. A local reset time choice appears in subscription rows. Distinguish live and next-start values. Administrative account details contain usage refresh, switch, limits, credits and history. Show user usage for selected window and model.
1. Admin only for global controls and named pool definitions. Same transport and CSRF rules as A and C.
2. Validate action and body against src/tui/ui.rs config_rows, src/proxy/server.rs and usage_controls.rs. Only changed settings are posted. Prompt for capture, sensitive destinations, routing, scheduler and destructive actions.
3. ConfigAction → typed draft → /settings, /codex, /grok or /scheduler-mode → config::update and live state if applicable. A percentage becomes a fraction. /account-limits replaces both overrides. /switch pins the chosen lane. /refresh-usage handles per-account outcomes. reset-credits → explicit confirmation → reset-credits/consume with one stable redeem_request_id across uncertain results. No mass reset or automatic restart.
4. Store only view preferences in browser storage. No secret retention. Read saved restart values separately from effective config. Show the actual rollout state after reload.
5. Bad input, refusal and network errors keep the prior values visible. An empty 200 is not proof of application. Never consume another credit to retry an uncertain request.
6. Match returned fields and applied/restart_required. Compare against all 23 active action names. Exclude inert RawIoRetention and config-file-only fields. Support remaining/used, countdown/absolute UTC, sorting, hiding exhausted accounts and usage filters.
7. Run Node, Rust and component tests and inspect the actual layouts including session details, role switching and phone flows.

## E · Provider authorization in a shared console

0. [Subscription sign-in](automatic-login.md) opens the chosen provider in a separate browser context. Claude is listed apart as a manual connection. Sign-in uses the existing accounts page. No desktop install, address transfer or embedded provider credentials.
1. POST /api/control/login/{start,status,code,cancel}. Origin, session, role and X-LLMux-CSRF are required. API-key providers are admin-only. Older clients without a flow retain their isolated loopback completion protocol.
2. A compatible provider and flow pair starts a short-lived server helper. Codex and Grok issue a device challenge. Claude uses `flow=code`: its own page shows a one-time code bound to the original state, and the operator pastes it into the drawer. Automatic return is not available for Claude, because the provider rejected the hosted return address on 2026-12-18. Claude browser starts return HTTP 422 (`unsupported`) before any helper launch or replacement of an existing job. Google and OpenRouter use exact HTTPS returns bound to the original web session. A browser return alone does not commit.
3. The signed-in tab can wait on one status POST per attempt. Device approvals or authenticated web returns wake that request. Claude has no waiting request. The pasted `code#state` goes to login/code only if its state matches this attempt. A lost reply is answered by login/status, and the page never sends the code twice by itself. Rust exchanges the grant, then waits for a fresh authorization check before registering the credential. OpenRouter also requires a check immediately before key issuance.
4. Closing the drawer cancels an unfinished login. Expiry terminates the helper. No credential is put in browser storage. A short-lived receipt can answer a lost response without repeating registration.
5. Reject a different principal, session or provider, a reused handle and an unexpected redirect. Error messages never include response bodies, temporary codes, verifier, tokens or cookies.
6. A successful status reports the actual account. Refetch the roster, dismiss the editor and focus the verified row. For every provider except Claude, test the popup returning without user or driver intervention. Connecting an existing identity can refresh its credential. A newly connected subscription starts in shared.


## Credential registration

After authenticating an operator, the console binds each attempt to its
session and grant revision. It rechecks both before committing. The helper
uses the selected port to find a same-owner Unix socket beside the config.
Only that socket serves the guard and registration operations. A TCP
listener replacing a stopped daemon cannot receive a provider credential.
The daemon checks the active and pending provider settings, including the
OAuth client used for Gemini, before merging the credential. The helper
verifies the saved identity after the acknowledged write.
