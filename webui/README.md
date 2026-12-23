# llmux web console

Run this Node service next to **one** llmux daemon. The browser speaks to the
console at the same origin. Only the service uses the daemon's admin key. See
the [user guide](../docs/web-dashboard.md) for roles, account assignment,
settings and how to read the numbers. [Console contract](../.prd/30-web-console.md).

## Install the UI

From the llmux source root, use Git, npm and Node.js 22.12+ or 20.x from 20.19.
The server uses Node built-ins. The component library needs a one-time build.

```sh
node webui/prepare-ui.mjs
```

This fetches [@2lab.ai/ui 0.53.0](https://github.com/2lab-ai/ui/tree/867b1e5dcc285ac8a6e65988a1961aa075cffdec)
at commit `867b1e5dcc285ac8a6e65988a1961aa075cffdec`, checks its version, runs
`npm ci --include=dev --ignore-scripts --no-audit --no-fund` and `npm run build`
in a fresh checkout, then checks the console's imports, including
`resource-picker.js`. The build is installed at `webui/ui-dist/` only after
those checks pass. This revision is sourced from Git. No npm release of this
version, CDN or change to another application's dependencies is required.

- To use an existing clone at that commit, run
  `node webui/prepare-ui.mjs /absolute/path/to/ui`. Only committed sources enter
  the build. npm still needs registry access or a populated cache.
- For a staged upgrade, set `UI_DIST` to a **new** absolute directory under an
  existing, trusted parent. Run the installer, then point the service at the
  same path and restart the web service. The installer refuses existing paths
  and links. Keep the previous build with its matching console for rollback.
- When copying the runtime, keep `server.mjs`, `prepare-ui.mjs`, `lib/`,
  `public/` and the entire generated `ui-dist/` together under `webui/`.
  Keep config and access files outside both
  asset directories. The server serves the kit from `/ui/` and revalidates
  assets. A missing picker returns HTTP 503 on page loads.
- Run `node webui/prepare-ui.mjs --check` with the service's `UI_DIST` to check
  the required entry files after copying. This reads files offline and leaves
  the installation untouched. The build step verifies source provenance.

## Local, single-user use

Start the daemon and run `node webui/server.mjs`. Open
`http://127.0.0.1:4780/`. With `AUTH` unset, every local visitor has
**administrator privileges**. The peer and Host must be loopback. Never
publish this mode through a tunnel or reverse proxy. An SSO owner pin also
blocks local access. Use the shared setup below on a multi-user host.

## Shared installation

1. Run as the account that owns the daemon. Set `LLMUX_CONFIG` to the absolute
   **server** config path used by that daemon (mode `0600`), with its existing
   `proxy.api_key`. Leave credentials there. A client-only remote profile does
   not supply the server config. Use the same loopback port for `LLMUX_URL`
   as the daemon. The console only reads saved settings when the daemon reports
   that path and the key matches. Changes go through the daemon API.
2. Configure the [access file](#access-file) before exposing the service.
3. For account manager sign-in to providers, or on a host without a desktop,
   build the [login helper](#provider-sign-in-without-a-host-desktop) before
   startup. The LaunchAgent example assumes the default Cargo output path.
4. Adapt [the LaunchAgent](deploy/ai.2lab.llmux-webui.plist.example) or set its
   environment in your service manager. Replace `HOME_DIR`, `PARENT_DOMAIN`,
   the source directory and the Node executable path. Keep `BIND=127.0.0.1`,
   `AUTH=soma` and a private, trusted `SOMA_AUTH_ME`. Keep credentials out of
   the service definition.
5. Configure DNS and HTTPS for both hosts in the [Caddy example](deploy/Caddyfile.example).
   Keep the bridge and logout routes on the existing sign-in host. Serve the
   console on its own origin. Set `PUBLIC_ORIGIN` and `SSO_ORIGIN` to their
   exact HTTPS origins including any nonstandard port, with no path. Preserve
   the browser Origin. Do not cache authenticated responses or log cookies,
   authorization headers, callback URLs or request bodies.
6. In separate fresh sessions, check the pinned owner, a member, an account
   manager and an unlisted identity against the [role table](../docs/web-dashboard.md#roles).
   Confirm a revoked grant stops working in an existing session. A 401 means
   sign-in is needed, 403 means the operation is denied, and 503 may indicate
   an unavailable issuer or access file. Reload after a 409 from an access edit.

The bridge validates the host session at `/auth/me` and sets an HttpOnly,
Secure, SameSite=Lax `llmux_sso` cookie. With a parent `COOKIE_DOMAIN`,
**all sibling subdomains receive this credential**. Use this layout only
inside a domain where every subdomain is trusted. Keep the matching logout
cookie rule in Caddy. API requests recheck the issuer and current grants.
Writes also require the exact origin, JSON and a session-bound CSRF token.

### Access file

Set `LLMUX_WEBUI_ACCESS_FILE` explicitly to a private, writable path, for
example `$HOME/.config/llmux-webui/access.json`. Use a directory owned by the
service account (mode `0700`) and a regular file (mode `0600`) without symlinks
or hard links.
The service creates a lock and atomically replaces the file on edits. Start
with the following shape, substituting identities verified with your issuer.
Use `"grants": []` if only the owner should be admitted initially.

```json
{
  "version": 1,
  "revision": 0,
  "admins": [
    { "email": "owner@example.test", "subject": "OWNER_SUBJECT" }
  ],
  "grants": [
    { "email": "member@example.test", "role": "member" },
    { "email": "manager@example.test", "subject": "MANAGER_SUBJECT", "role": "account_manager" }
  ]
}
```

- With `AUTH=soma` and an explicit file, include at least one administrator
  with both `email` and `subject`. A pinned owner must also have
  `isAdmin: true` upstream. Other upstream administrators need their own grant
  to enter. A missing or invalid required file prevents startup and denies
  access if it becomes invalid later. Configure owners on the server. The web
  editor can grant only `member` and `account_manager`.
- A subject is the issuer's stable, case-sensitive `user.slackUserId` from
  `/auth/me`. Verify it independently. A pinned grant matches by subject
  alone. Never take a subject from a browser form or an unverified address.
  Use subject bindings for Slack or Microsoft sign-ins. An email-only grant
  works for Google sign-in through an issuer that verifies the address.
- Keep addresses and subjects unique. When editing manually, preserve
  bindings, increment `revision` and replace the file atomically while the
  console is stopped. The web editor preserves subject bindings on role changes.
- For legacy installations without an explicit path, the default is
  `<LLMUX_CONFIG>.web-access.json`. When absent, upstream administrators can
  sign in. Use an explicit pinned file for shared production installations.

### Provider sign-in without a host desktop

Build the optional helper from the **same source revision** as the console.

```sh
cargo build --locked --release --example webui-login
export LLMUX_WEBUI_LOGIN_HELPER="$PWD/target/release/examples/webui-login"
```

Pass the absolute executable path to the service. Protect the executable from
modification by other users. The helper accepts only a literal loopback daemon
URL (`http://127.0.0.1:3456` or `http://[::1]:3456` with the actual port),
an absolute config path and the provider's default endpoints. On macOS
and Linux the daemon owns a mode-0600 Unix socket named
`.llmux-login-<port>.sock` beside its config. The helper uses that socket
for capability verification and credential registration. There is no TCP
fallback. Run both as the owner of the config file (mode 0600) and parent
directory (mode 0700 or 0755). If the socket is missing or permissions
are unsafe the helper cannot register a credential. Check your configuration
path length against the platform Unix socket limit. For Gemini
configure the [OAuth client](../docs/configuration.md) on the server. If using
environment credentials, supply `LLMUX_GEMINI_CLIENT_ID` and
`LLMUX_GEMINI_CLIENT_SECRET` privately to the web process as well.

The operator completes sign-in in their own browser. The helper keeps provider
tokens server-side and supplies the authorized account to the local daemon
only after the console rechecks the original session and grant. See the
[browser handoff](../docs/web-dashboard.md#connect-a-subscription) for
provider-specific steps. Hosted returns are available for a configured Google
web client and OpenRouter. Preserve the public HTTPS origin and forward GET
requests to `/oauth/gemini` and `/oauth/openrouter/<nonce>` directly to this server. Exclude
callback codes/state and all login bodies from access, analytics and proxy/error
logs, including reverse-proxy errors that record the request URI. Disabling access
logging alone does not remove URI fields from proxy error logs. Bypass
any external SSO redirect on these paths. The WebUI itself requires the original
SSO session and rejects missing or mismatched state without redirecting the
request. On a transient identity service outage, only the identity lookup is
retried once. A callback alone cannot authorize a write.

For Google, register `<PUBLIC_ORIGIN>/oauth/gemini` exactly as an authorized
redirect URI for the web OAuth client that the helper and daemon both use.
A client registered only for a desktop loopback URI cannot receive this
web return. Do not replace a client used by existing accounts without
planning reauthorization. Standalone desktop login still uses loopback.

Claude is connected by hand with a one-time code. The console starts
`provider=claude,flow=code` and asks for Claude's own code page,
`https://platform.claude.com/oauth/code/callback`, as the return address. After
approval that page shows `code#state`. The operator pastes it into the console.
The browser sends it to `login/code` only if the state matches the login it
started, and the server checks the state again. The console never reads the
clipboard and does not listen for a paste outside the code field. If the reply is
lost, the browser asks for the receipt. It does not send the code again by itself.

Automatic return is not available for Claude. On 2026-12-18 the provider rejected
the hosted return address for the existing subscription client with
“is not supported by client.” Sharing CLI/TUI/Islands OAuth code does not register
a new redirect URI. `provider=claude,flow=browser` returns HTTP 422 (`unsupported`)
before a helper starts or an existing job is replaced. There is no native-app,
server-side browser or proxied-page route. Local and native login are unchanged.

The previous WebUI-to-Islands bridge is retired. `/api/islands-login/*` returns
410 so already-open native attempts stop. The WebUI emits no native launch URI
and no longer accepts `flow=islands`. Ordinary remote Islands management through
`/llmux/*` and its role-bearing keys is unchanged.

Approval is bounded by five minutes; a matched final-second callback or code gets up
to 25 seconds for exchange, then the existing 15-second commit timeout and
30-second receipt retention. The initiating browser must still pass current
role, revision, CSRF and daemon checks before saving. Cancellation invalidates
the attempt. See [connect a subscription](../docs/web-dashboard.md#connect-a-subscription).
Codex and Grok device polling stays inside the server helper. Only a public
verification page and user code go to the signed-in browser. An outstanding
same-origin POST can wait up to 15 seconds for approval. Configure the proxy
to allow that wait plus token exchange and registration time. On a gateway
timeout, the drawer falls back to short status requests for the same login.
The server checks the original session and current grant again before saving. A popup
close, focus change or message from another origin cannot authorize a write.

SSO account managers require this helper for provider sign-in. Without it,
administrators can use the daemon's desktop sign-in flow. To use that mode,
remove the `LLMUX_WEBUI_LOGIN_HELPER` entry from the LaunchAgent example
when the helper is not installed.

Use a matching daemon for browser registration, pause/resume, removal,
pool creation and subscription assignments. A compatible server advertises
`guarded_writes`. Both the WebUI and helper require this signal before
registering a browser credential. HTTP 412 means the provider configuration
changed, including a change of Gemini OAuth client. Apply pending changes
and start a new login. Each edited row has an opaque version, checked with the
live roster and the merged configuration while holding the write lock.
An account replaced under the same label requires a refresh. Browser login
checks the running and saved provider endpoints and the upstream account
identity. A lost completion reply can be retrieved for 30 seconds by the
initiating browser session while its grant is unchanged. A request approved
just before expiry can finish its bounded registration. If the write outcome
cannot be confirmed, inspect the roster before starting another login.

For **Anthropic API key** creation, the console checks a fresh roster and
reserves the same 23-character suffix. It sends the requested label in
`web_login_name`, `create_only: true`, and a separate random fallback name.
Updated daemons check the requested label under the config write lock.
Older daemons store the unique fallback, including its suffix, so a
concurrent writer cannot turn the typed label into an upsert target.
This applies to web creation only. The daemon's CLI behavior is unchanged.

## macOS Islands over the same HTTPS hostname

Enable the existing SSO deployment with the exact `PUBLIC_ORIGIN` and
a trusted loopback TLS reverse proxy. Forward `/llmux/*` to this Node service
as well as the browser routes. Replace `X-Forwarded-Proto` and
`X-Forwarded-Host` at the proxy. Never log API keys or login query strings.
Keep `LLMUX_URL` on a literal loopback HTTP address. The adapter accepts
only the native dashboard and subscription operations with an issued
`x-api-key`. It rejects browser cookies, cross-origin requests and redirects.
Each operation uses the original key at the daemon's restricted
`/llmux/islands/` endpoints. Even a full administrator key is limited to
the subscription projection on this host. No model inference proxy is added.

Manage grants in [API 키 권한](../docs/web-dashboard.md#delegate-one-api-key).
Use a dedicated key per device to make revocation independent.

## Environment reference

| Variable | Default or purpose |
|---|---|
| `PORT`, `BIND` | `4780`, `127.0.0.1`. Wildcard binds are refused. |
| `LLMUX_URL` | `http://127.0.0.1:3456` |
| `LLMUX_CONFIG` | `~/.config/llmux.json` |
| `LLMUX_WEBUI_ACCESS_FILE` | See [access file](#access-file). |
| `LLMUX_WEBUI_LOGIN_HELPER` | Absolute executable path. Unset uses the administrator-only daemon login flow. |
| `LLMUX_ACTIVITY` | `$XDG_STATE_HOME/llmux/activity.jsonl`, falling back to `~/.local/state/llmux/activity.jsonl`. Reads the last 160 MiB. |
| `SOMA_CLAUDE_ROOT` | `/opt/soma-work/dev/.claude/projects` |
| `TRANSCRIPT_ROOTS` | Comma-separated roots, default `~/.claude/projects,$SOMA_CLAUDE_ROOT`. Limit these to transcripts the administrators should see. |
| `UI_DIST` | `webui/ui-dist` alongside `server.mjs` |
| `AUTH`, `SOMA_AUTH_ME` | Unset for local use. Set `AUTH=soma` for SSO. Issuer defaults to `http://127.0.0.1:33000/auth/me`. |
| `SSO_ORIGIN`, `PUBLIC_ORIGIN`, `COOKIE_DOMAIN` | Sign-in host, console host and shared cookie domain for the two-host configuration. |

## Verification

From the repository root, run `node --test webui/test/*.test.mjs` and
`cargo test --locked --example webui-login`. The HTTP and helper fixtures
use isolated test data and require no live provider grants.


### Approval and automatic return

With the pinned UI build present, a development machine with Playwright and
its browsers can run the isolated browser check from the repository root.
The hosted-login check also uses OpenSSL to create a temporary local HTTPS certificate.

```sh
node webui/test/approval.browser.mjs chromium webkit firefox
node webui/test/claude-login.browser.mjs chromium webkit firefox
```

Use `PLAYWRIGHT_MODULE` for an absolute path to a local Playwright entry
point if it is not on the module search path. On a development computer
with Chrome installed, use `HEADED=1 CHROME_CHANNEL=chrome node webui/test/approval.browser.mjs chromium`
to run with Chrome's normal popup blocking enabled. The browser uses fixture
origins and no real provider grants. For Codex and Grok it presses the
provider's approval button once, then observes the window count, original
tab, row focus and dismissal of the editor without any further input.
The `claude-login.browser.mjs` test first checks the manual Claude login. The picker
offers Claude under its manual label. One click opens one window and sends one
`login/start` with `flow=code`. The code field is visible. A code from another login
is refused in the page and never sent. Cancel ends the login with nothing registered.
This test does not submit a valid code. The unit and helper tests cover that step.
Its automatic hosted returns use a **Gemini fixture**.
It runs the actual `server.mjs` HTTP, SSO middleware, control handler, subscription UI
and callback response behind a temporary local HTTPS proxy, preserving browser
cookies and Origin headers. External SSO, the daemon and provider/helper exchange
are synthetic. The Gemini runs cover approval, COOP isolation, blocked-popup retry and cancellation,
including exactly one persisted receipt and no input after approval. The HTTP tests cover cross-session access, role
revocation and replay separately. Set `SHOT_DIR` to an existing directory to
capture the provider picker, the Claude code field and the verified account.

**Verification scope, 2026-12-18:** the observed Claude hosted callback was
rejected by the provider. Earlier simulated success did not establish redirect
support. Automated tests cover the manual Claude login and the shared callback with
simulated grants; they do not prove a real provider exchange or account enrollment.
Claude is connected by hand in this WebUI. Automatic return is not available for it.
