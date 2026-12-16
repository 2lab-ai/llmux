# Delegating subscription management to an issued key
Status: implemented
Date: 2026-12-16

## Boundaries

- CLI, TUI, the existing WebUI dashboard and Islands share one daemon. Web sign-in and client keys have independent lifecycles. An email grant never promotes the keys belonging to that address.
- An administrator selects a client key in WebUI. Existing keys start without the grant. Keys issued with `--account-manager` carry it from the beginning. Revoking this role leaves the issued secret, its model access, existing assignments and lifetime attribution intact. Suspending or revoking the key stops all access. Existing administrator keys are outside this editor.
- On another Mac, use the existing connection settings with an HTTPS API host, port and the selected key. The subscription panel supports browser login, pause/resume, removal and individual pool assignment. The login callback terminates on the viewing Mac. The local CLI-authenticated administrator connection keeps its existing behavior.

## Trace

1. Web administrator → GET /api/control → GET /llmux/keys → id, label, role. Select the key and review its new role. POST /api/control/keys/role {id, role, expected_role} → allowlisted POST /llmux/keys/role → fresh config under write lock → client_keys entry and live registry → receipt plus reread. A stale choice, missing key, suspended grant or admin target is rejected. No browser receives the secret, prefix or digest.
2. A local administrator can also issue an account-manager key through the CLI. The issuance response shows the new secret once. The role is an optional field on an ordinary credential so an older daemon does not grant new privileges by mistake. Suspension, rotation and revocation invalidate pending work.
3. Islands supplies X-API-Key. On a direct connection the daemon checks the key. On the shared HTTPS endpoint the dashboard service forwards only the native operation allowlist with the client's key. No cookie, ambient administrator credential, fallback upstream or arbitrary URL is used. The server projects only subscription rows, quotas and pool destinations. Private request content, key secrets, account credentials, logs, host paths and personal usage never appear.
4. Browser login exchanges a provider-specific challenge, with state and PKCE as required. Only the initiating key can complete or cancel it. The Mac exclusively reserves the IPv4 and IPv6 loopback addresses on one port before requesting the challenge, then accepts one validated return. The daemon verifies it before exchanging it. Grok uses its device-code flow. Recheck the current grant under the same write lock that changes a subscription. Never open a browser on the shared host for a delegated login.
5. For existing subscriptions the client submits the original account name with explicit pause or removal confirmation, or the selected pool and optional loan time. Carry the version of the selected tile through confirmation even if the roster refreshes. Validate the grant, account generation and merged credential under the write lock. Refresh after acknowledgment. Reject any other privileged operation including settings, raw records, arbitrary credential injection and key administration.
6. Tests cover a pair of independent keys, cold restart, promotion and demotion, raw denial, identity changes during OAuth, the filtered build context, existing local admin behavior and the Swift client. Mock all provider exchanges for tests.
