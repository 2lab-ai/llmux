//! Model catalog served by `GET /models` and `GET /llmux/models`.
//!
//! Descriptive metadata — the ids, human names, reasoning-effort menus, and
//! context windows of the KNOWN models: a curated set plus the live grok pin.
//! This is NOT an exhaustive list of everything routable: at request time the
//! grok provider passes ANY `grok-*` id through verbatim, so a config that
//! pins an id outside the curated set still works — it simply appears here as
//! a synthesized row with null metadata (see [`catalog`]). This module carries
//! no request-shaping/acceptance logic (that lives per provider). One dynamic
//! bit: the grok family alias `"grok"` attaches to whichever grok id is the
//! live pin, mirroring [`crate::provider::grok`]'s bare-`grok` routing.
//!
//! Sources (evidence gathered 2026-07-14; claude rows re-curated 2026-07-27;
//! fable alias rolled to 5.1 on 2026-09-02; claude rows re-curated 2026-09-23
//! to add the `claude-opus-5-5` pair and roll the floating `opus` alias off
//! `claude-opus-5[1m]` onto `claude-opus-5-5[1m]`; grok rows re-probed
//! 2026-09-23 for the `grok-4.7` row and the default-pin roll 4.6 → 4.7;
//! fable alias rolled to 5.2 and `terra` to `gpt-6.1-terra` on 2026-11-10;
//! `sol` rolled to `gpt-6.2-sol` and `astra` to `gpt-6.2-astra[1m]`, Opus
//! 4.6's effort menu corrected and the dead OpenRouter rows retired on
//! 2026-11-18; the Gemini 4 Neon / Carbon / Hydrogen rows and their
//! `neon` / `carbon` / `hydrogen` aliases added, and Argon given an effort
//! menu, on 2026-11-21; the `gpt-6.3-astra` pair added and `astra` rolled
//! onto it, the four bare Opus / Sonnet rows raised to 1M and two dead
//! OpenRouter rows retired on 2026-12-13; the `claude-opus-5-6` /
//! `claude-sonnet-5-6` pairs added with `opus` / `sonnet` rolled onto them,
//! and the Gemini Helium level rows with their `helium` alias, on
//! 2026-12-22):
//! - Opus 5.6 / Sonnet 5.6: platform.claude.com/docs/en/models/overview,
//!   /models/opus-5-6/overview and /models/sonnet-5-6/overview, read
//!   2026-12-22: `claude-opus-5-6` and `claude-sonnet-5-6` released
//!   2026-12-21, 1,000,000 context, 128k output, efforts low..max. Claude
//!   Code model-config (same day): "v2.1.354: `opus` resolves to Opus 5.6 and
//!   `sonnet` to Sonnet 5.6", and "Use Claude Code v2.1.354 or later with
//!   Opus 5.6 and Sonnet 5.6" (the Agent SDK bridge pins 0.3.354 = Claude
//!   Code 2.1.354 for it). The 5.5 shape: a `[1M]` row owning the family
//!   alias and a bare row, both 1M (the suffix "has no effect" on Opus 4.7+ /
//!   Sonnet 5+).
//! - Fable 5.2: platform.claude.com/docs/en/models/fable-5-2/overview and
//!   the pricing page, read 2026-11-10: `claude-fable-5-2` released
//!   2026-11-09, 1,000,000 context (the default and the maximum; no 200K
//!   mode), 128k output. One `[1m]` row like Fable 5.1, no bare twin: Claude
//!   Code 2.1.321 accepts the suffix on Fable but ignores it (its baked record
//!   has `native_1m` and no `supports_1m_suffix`), and resolves its own
//!   `fable` alias to `claude-fable-5-2` — so the floating `fable` alias
//!   moved off `claude-fable-5-1[1m]` here too (same roll as 2026-09-02).
//! - Haiku 5.5: platform.claude.com/docs/en/models/haiku-5-5/overview,
//!   read 2026-10-08: released 2026-10-07, 1M context, 128k output. The
//!   `claude-haiku-4-5` row was retired 2026-10-23 (user decision): its ids
//!   float to the `haiku` owner on Claude Code / Agent SDK–shaped requests via
//!   [`SUPERSEDED_CLAUDE_IDS`].
//! - Claude rows: user-curated 2026-07-27, and they live in [`CLAUDE_MODELS`]
//!   — that const is the SSOT for both these rows and the alias→id resolution
//!   in [`crate::provider::anthropic`] (Claude Code model picker; `[1m]`
//!   suffix marks the 1M-context variant ids). The effort menus are the Claude
//!   Code `/effort` levels, applied per the user contract — llmux itself does
//!   NOT shape claude request PARAMETERS (effort/thinking are client metadata,
//!   advertised here and passed through). It DOES normalize the outbound
//!   `model` field: [`crate::provider::anthropic`] resolves a curated alias —
//!   or, on a request that floats, a superseded id ([`SUPERSEDED_CLAUDE_IDS`])
//!   — to its catalog id and
//!   strips the `[1m]` context suffix, with [`CLAUDE_MODELS`] as the mapping
//!   source.
//! - Codex context windows and effort menus: the openai/codex model catalog
//!   (`models-manager/models.json`), fetched 2026-07-14, re-fetched
//!   2026-09-07 for generation 6, 2026-10-06 (commit d63a9b83) for
//!   `gpt-6.1-sol` / `gpt-6-sol` / `gpt-6-luna`, 2026-11-10 (HEAD
//!   caae161dd0c8; the entry landed in commit 126a0ee92ed2) for
//!   `gpt-6.1-terra`, 2026-11-18 (commit 6c0cee502d21, 2026-11-17) for
//!   `gpt-6.2-sol` / `gpt-6.2-astra` and 2026-12-13 (commit 219674a394f6,
//!   2026-12-11) for `gpt-6.3-astra`. `gpt-6.3-astra`, `gpt-6.2-sol/astra`,
//!   `gpt-6.1-sol/terra`, `gpt-6-astra`, `gpt-6-sol` and `gpt-5.6-sol/terra`
//!   support low..ultra; `gpt-6-luna` and `gpt-5.6-luna` low..max (`gpt-5.5`,
//!   low..xhigh, left the catalog on 2026-11-19, #309). The base rows carry the models.json `context_window`:
//!   500,000 on `gpt-6.2-sol`, `gpt-6.1-terra` and (since 6c0cee502d21
//!   raised it from 272,000) `gpt-6.1-sol`; 272,000 on `gpt-6.3-astra`,
//!   `gpt-6.2-astra` and every generation-6 row (astra was the only gen-6
//!   tier until 2026-09-22). The `[1m]` rows are the codex side of the `[1m]` opt-in
//!   and carry OpenAI's published ~1,050,000-token window rather than the
//!   catalog figure; live probes 2026-08-21 against the ChatGPT-account
//!   backend corroborate it on SOL specifically (910,229 accepted, ~936k
//!   rejected) and reach only 555,029 accepted on terra — astra's `[1m]` row
//!   rides OpenAI's published figure and has NOT been probed through the
//!   daemon.
//! - Grok context windows / names: the live `cli-chat-proxy` `/v1/models`
//!   probe — `grok-4.5` ctx 500000 (2026-07-14), `grok-4.6` ctx 500000, name
//!   "Grok 4.6" (2026-08-13), `grok-4.7` ctx 500000, name "Grok 4.7"
//!   (2026-09-23; the same response also lists `grok-4.7-build-fast`, which is
//!   NOT curated). Re-probed 2026-10-12: same ids and menus, but the response
//!   now carries `context_window` 256000 on all four ids next to
//!   `context_windows` [256000, 500000]. The rows keep 500000, the upper
//!   `context_windows` entry; a 306,103-input-token `grok-4.7` request through
//!   the daemon was accepted that day, so the 256000 default is not enforced
//!   for `grok-4.7` (the 500000 ceiling itself and `grok-4.6` / `grok-4.5`
//!   above 256000 were not re-probed; `docs/models.md`, sweep 2026-10-12).
//!   Grok effort menus come from
//!   [`crate::provider::grok::thinking_levels_catalog`] (models with no
//!   thinking support get an empty menu). The curated grok set is `grok-4.7`
//!   (plus its opt-in `grok-4.7[1m]` picker twin), `grok-4.6` and `grok-4.5`;
//!   any other `grok-*` id passes through at request time and synthesizes a
//!   null-metadata row when pinned.
//! - Gemini ids: the live Antigravity `v1internal:fetchAvailableModels`
//!   response of 2026-10-15 (`gemini-3.8-flash-{high,medium,low}`, ctx
//!   1,048,576; this account lists Argon only as `gemini-4-argon-disabled`,
//!   a paid-plan model — docs/gemini/spec.md). Context 1,048,576 on every
//!   row but the Neon rows: ai.google.dev model pages, Gemini 3.8 Flash
//!   (updated 2026-09-02) and Gemini 4 Argon (updated 2026-10-14), and
//!   aistudio.google.com's Carbon, Hydrogen and Neon pages (read 2026-11-21).
//!   The Neon rows carry 524,288: the Antigravity models page (read
//!   2026-11-21) gives Neon "Up to 512K tokens". The Gemini 4 rows (Neon,
//!   Hydrogen, Argon and Carbon) landed 2026-11-21 as one row per model with
//!   an effort menu and were reshaped the same day, on the owner's
//!   instruction, into one row per thinking-level id
//!   (`gemini-4-<name>-high|-xhigh|-medium|-low`, XHigh on Neon and Hydrogen
//!   only), the way Antigravity serves and lists them (Google publishes
//!   `gemini-4-neon-xhigh`, third parties the rest). Like the 3.8 Flash rows
//!   they carry the level in the id and have an empty effort menu.

use std::borrow::Cow;

use serde::Serialize;

/// One catalog row. Field order is the serialized JSON key order:
/// `id, aliases, name, efforts, max_context, group, input_modalities`. `id`/`name` are `Cow`
/// so curated rows stay zero-alloc `&'static str` while a synthesized
/// out-of-catalog pin row can own its slug.
#[derive(Debug, Clone, Serialize)]
pub struct ModelEntry {
    /// Concrete upstream model id.
    pub id: Cow<'static, str>,
    /// Extra request slugs that resolve to this id (family/variant aliases).
    pub aliases: Vec<String>,
    /// Human-facing display name.
    pub name: Cow<'static, str>,
    /// Accepted `reasoning.effort` values, low→high; empty when the model
    /// takes no reasoning field.
    pub efforts: &'static [&'static str],
    /// Context window in tokens, or `None` when unpublished.
    pub max_context: Option<u64>,
    /// Backend group: `claude`, `codex`, `grok`, `openrouter`, or `gemini`.
    pub group: &'static str,
    /// Input kinds llmux delivers to this model: `text`, `image`, and `audio`
    /// on the models Codex lists with audio ([`takes_audio`]). Only `audio`
    /// is enforced here (`.prd/29-audio-input.md`); images follow each
    /// backend's translator.
    pub input_modalities: &'static [&'static str],
}

/// The default `input_modalities` (Codex's `default_input_modalities`).
pub const TEXT_IMAGE: &[&str] = &["text", "image"];
const TEXT_IMAGE_AUDIO: &[&str] = &["text", "image", "audio"];

/// Codex models whose `input_modalities` list `audio` (openai/codex
/// models.json @ 219674a394f6, 2026-12-11): GPT-6.3 Astra only. Every other
/// model is `text, image`.
const AUDIO_INPUT_MODELS: &[&str] = &["gpt-6.3-astra"];

/// Whether `upstream_model` (a codex slug; case and one `[1m]` suffix
/// ignored) takes audio input.
pub fn takes_audio(upstream_model: &str) -> bool {
    let model = upstream_model.trim().to_ascii_lowercase();
    let model = model.strip_suffix("[1m]").unwrap_or(&model);
    AUDIO_INPUT_MODELS.contains(&model)
}

/// A row whose model llmux knows nothing about (an out-of-catalog OpenRouter
/// pin): text only, nothing more is claimed.
const TEXT_ONLY: &[&str] = &["text"];

/// Claude effort menu — the Claude Code `/effort` levels, per the user
/// contract (llmux shapes no claude request PARAMETERS, only the outbound
/// `model`; these values are client metadata).
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Claude Opus 4.6's menu: no `xhigh`. Its record in the Claude Code 2.1.327
/// binary lists the `effort` and `max_effort` capabilities but not
/// `xhigh_effort` (every other catalog row has all three), and
/// https://code.claude.com/docs/en/model-config (read 2026-11-18) says Opus
/// 4.6 accepts low / medium / high / max, with `xhigh` falling back to
/// `high`. Advertising `xhigh` would offer a level the model never runs.
const CLAUDE_EFFORTS_OPUS_4_6: &[&str] = &["low", "medium", "high", "max"];

/// The effort menu of a [`CLAUDE_MODELS`] row: [`CLAUDE_EFFORTS`], except on
/// the rows whose model lacks a level.
fn claude_efforts(id: &str) -> &'static [&'static str] {
    match id {
        "claude-opus-4-6[1m]" => CLAUDE_EFFORTS_OPUS_4_6,
        _ => CLAUDE_EFFORTS,
    }
}

// ---- codex effort menus (openai/codex models.json, 2026-07-14;
//      gpt-6-astra added from the 2026-09-07 fetch) ----
/// The full six-level menu, shared by `gpt-6.2-sol/astra`,
/// `gpt-6.1-sol/terra`, `gpt-6-astra`, `gpt-6-sol` and `gpt-5.6-sol/terra`.
const CODEX_EFFORTS_FULL: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
/// The `gpt-6.3-astra` menu: the full six plus `persistent` — models.json @
/// 219674a lists it for that model only. llmux sends it as `disabled`
/// (`provider::codex::PERSISTENT_EFFORT`, #349).
const CODEX_EFFORTS_PERSISTENT: &[&str] = &[
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];
const CODEX_EFFORTS_LUNA: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// The curated claude catalog — SSOT for BOTH the `/models` rows below and the
/// alias→id resolution in [`crate::provider::anthropic`]. Before this table
/// existed the aliases were advertised by `/models` but never honored upstream
/// (a bare `opus` was forwarded verbatim and 404'd at api.anthropic.com).
/// Adding a model = one row here; the alias follows automatically.
/// Tuple = (id, aliases, display name, max_context).
///
/// Every row advertises 1,000,000 (the bare Opus 5.6 / Sonnet 5.6 rows from
/// their start, 2026-12-22). The bare Opus 5.5 / Opus 5 / Sonnet 5.5 /
/// Sonnet 5 rows carried 200,000 until 2026-12-13 — the window Claude Code
/// 2.1.283 used for them behind a custom `ANTHROPIC_BASE_URL` (measured
/// 2026-09-28). Anthropic publishes 1M for all four
/// (platform.claude.com/docs/en/models/overview, read 2026-12-13), and Claude
/// Code 2.1.285 "Changed sessions behind a custom ANTHROPIC_BASE_URL to use
/// the 1M context window of models that have one (Opus 4.7+, Sonnet 5+,
/// Fable)"; the model-config page: "Fable models, Sonnet 5 and later, Haiku
/// 5.5, and Opus 4.7 and later get the 1M window with no `[1m]` variant". So
/// the bare/`[1M]` split is display-only for these families on current
/// clients; the rows and names stay. Opus 4.6 reaches 1M only through the
/// suffix, so it stays a single `[1m]` row.
pub(crate) const CLAUDE_MODELS: &[(&str, &[&str], &str, u64)] = &[
    // Fable 5.2 (released 2026-11-09): native 1M, so one `[1m]` row and no
    // bare twin, the Fable 5.1 pattern. Owns the floating `fable` alias since
    // 2026-11-10.
    (
        "claude-fable-5-2[1m]",
        &["fable", "fable-5-2"],
        "Claude Fable 5.2",
        1_000_000,
    ),
    // `fable` moved to Fable 5.2 on 2026-11-10; the version alias stays.
    (
        "claude-fable-5-1[1m]",
        &["fable-5-1"],
        "Claude Fable 5.1",
        1_000_000,
    ),
    ("claude-fable-5[1m]", &[], "Claude Fable 5", 1_000_000),
    // Opus 5.6 (released 2026-12-21): owns the floating `opus` alias since
    // 2026-12-22, when Claude Code 2.1.354 moved its own `opus` to it.
    (
        "claude-opus-5-6[1m]",
        &["opus", "opus-5-6"],
        "Claude Opus 5.6 [1M]",
        1_000_000,
    ),
    ("claude-opus-5-6", &[], "Claude Opus 5.6", 1_000_000),
    // `opus` moved to Opus 5.6 on 2026-12-22; the version alias stays.
    (
        "claude-opus-5-5[1m]",
        &["opus-5-5"],
        "Claude Opus 5.5 [1M]",
        1_000_000,
    ),
    ("claude-opus-5-5", &[], "Claude Opus 5.5", 1_000_000),
    (
        "claude-opus-5[1m]",
        &["opus-5"],
        "Claude Opus 5 [1M]",
        1_000_000,
    ),
    ("claude-opus-5", &[], "Claude Opus 5", 1_000_000),
    ("claude-opus-4-8[1m]", &[], "Claude Opus 4.8", 1_000_000),
    ("claude-opus-4-6[1m]", &[], "Claude Opus 4.6", 1_000_000),
    // Sonnet 5.6 (released 2026-12-21): owns `sonnet` since 2026-12-22. Like
    // Opus 5.6 it cannot turn thinking off ([`claude_thinking_always_on`]).
    (
        "claude-sonnet-5-6[1m]",
        &["sonnet", "sonnet-5-6"],
        "Claude Sonnet 5.6 [1M]",
        1_000_000,
    ),
    ("claude-sonnet-5-6", &[], "Claude Sonnet 5.6", 1_000_000),
    // `sonnet` moved to Sonnet 5.6 on 2026-12-22; the version alias stays.
    (
        "claude-sonnet-5-5[1m]",
        &["sonnet-5-5"],
        "Claude Sonnet 5.5 [1M]",
        1_000_000,
    ),
    ("claude-sonnet-5-5", &[], "Claude Sonnet 5.5", 1_000_000),
    (
        "claude-sonnet-5[1m]",
        &["sonnet-5"],
        "Claude Sonnet 5 [1M]",
        1_000_000,
    ),
    ("claude-sonnet-5", &[], "Claude Sonnet 5", 1_000_000),
    // Anthropic model page, read 2026-10-08: native 1M context on both ids.
    // The suffix also selects Claude Code's 1M context display.
    (
        "claude-haiku-5-5[1m]",
        &["haiku", "haiku-5-5"],
        "Claude Haiku 5.5 [1M]",
        1_000_000,
    ),
    ("claude-haiku-5-5", &[], "Claude Haiku 5.5", 1_000_000),
];

/// Claude ids that are no longer served as themselves: a request naming one is
/// rewritten to whichever row CURRENTLY owns the mapped family alias, exactly
/// as if the client had sent the alias. Tuple = (superseded id, family alias).
/// A superseded id is never also a [`CLAUDE_MODELS`] row — a row whose
/// requests are rewritten to another model must not be advertised.
///
/// `claude-haiku-4-5` → `haiku` (user decision 2026-10-23): the daemon ledger
/// for 2026-10-06..2026-10-23 holds ~3,300 requests on `claude-haiku-4-5` /
/// `claude-haiku-4-5-20251001` — Claude Code / Claude Agent SDK built-in
/// Haiku-tier traffic (session titles, `quota` probes, an SDK heartbeat bot,
/// `model: haiku` subagents in sessions not launched by `llmux run`) that the
/// `haiku` alias float of 2026-10-08 never reached, because the client sends
/// the explicit id. This deliberately reverses the 2026-10-08 "the explicit
/// 4.5 id stays available" stance, for Haiku 4.5 ONLY: other version-pinned
/// ids and aliases (`claude-opus-4-8[1m]`, `opus-5`, `sonnet-5`, …) still do
/// NOT float — that would be silent model substitution.
///
/// The float is CONDITIONAL and routing-only. [`crate::provider::anthropic`]
/// applies [`resolve_superseded_claude_id`] only to a Claude Code / Agent
/// SDK–shaped body or the bare `quota` probe (its `floats_superseded_ids`):
/// live probes on 2026-10-23 showed Haiku 5.5 on the subscription endpoint
/// refusing (429) every request whose first system block is not one of those
/// shapes, while Haiku 4.5 accepted them — so a bare or custom-system request
/// naming a 4.5 id keeps reaching Haiku 4.5, as does one with non-default
/// sampling (Haiku 5.5 400s `temperature` ≠ 1, `top_p`, `top_k`). The Agent
/// SDK (Responses) path
/// floats aliases only. Accounting keeps a superseded id as itself, so history
/// recorded before the float keeps its Haiku 4.5 identity and price;
/// `proxy::forward` records a floated request under the served id.
pub(crate) const SUPERSEDED_CLAUDE_IDS: &[(&str, &str)] = &[("claude-haiku-4-5", "haiku")];

/// The curated grok catalog, newest first. Tuple = (id, display name,
/// max_context); effort menus are looked up per id in
/// [`crate::provider::grok::thinking_levels_catalog`] rather than duplicated
/// here. The `"grok"` family alias is NOT in this table — it belongs to
/// whichever row IS the live pin (see [`catalog`]): pinning the base slug
/// `grok-4.7` keeps the alias on the base row, and the `[1m]` twin is never
/// PREFERRED over it. Pinning the suffixed id itself (`grok-4.7[1m]`) does put
/// the alias on the twin — that is the operator's explicit choice, not a
/// default llmux picks for them.
///
/// `grok-4.7[1m]` is an EXPLICIT OPT-IN picker row, not a second model: the
/// `[1m]` suffix is a client-side context denominator that the grok provider
/// strips before the request leaves llmux (`CLIENT_CONTEXT_SUFFIX` in
/// [`crate::provider::grok`]), so the twin and the base row reach xAI as the
/// same slug. `max_context` stays 500_000 on BOTH, because that is xAI's real
/// window (live `/v1/models` probe).
///
/// It is deliberately NOT the astra arrangement, and the reason is catalog
/// PRESENTATION, not the client's window: a bare `grok` submitted by Claude
/// Code gets its 200k assumption either way (the client sizes off the
/// submitted id, and alias ownership only decides the upstream slug — same
/// correction as the codex comment below). What alias ownership WOULD change
/// is what llmux advertises as the family default: the `[1M]` row would become
/// the row `/llmux/models` names as the owner of `grok`, i.e. llmux would
/// present the 1M-denominated id as the default face of the family. Since
/// Claude Code turns that id into an 800k usable budget while xAI cuts off at
/// 500,000 (a session past 500k is rejected UPSTREAM while the client still
/// shows headroom), the conservative presentation wins: the base row is the
/// advertised default, and the twin is something a user reaches for
/// deliberately. Its display name carries the caveat (`(500k upstream)`) so
/// the picker itself discloses the gap rather than the docs alone.
const GROK_MODELS: &[(&str, &str, u64)] = &[
    ("grok-4.7", "Grok 4.7", 500_000),
    ("grok-4.7[1m]", "Grok 4.7 [1M] (500k upstream)", 500_000),
    ("grok-4.6", "Grok 4.6", 500_000),
    ("grok-4.5", "Grok 4.5", 500_000),
];

// ---- openrouter effort menus (live `GET /api/v1/models`
//      `reasoning.supported_efforts`, 2026-08-21, re-sorted low→high) ----
const OR_EFFORTS_NEMOTRON_ULTRA: &[&str] = &["medium", "high"];
const OR_EFFORTS_NONE: &[&str] = &[];

/// The curated OpenRouter catalog — SSOT for BOTH the `/models` rows and the
/// `or-…` → upstream-slug resolution in [`crate::provider::openrouter`].
///
/// Column 0 is the id llmux ADVERTISES and the client SENDS
/// (`or-nemotron-3-ultra`); column 1 is the OpenRouter slug it is rewritten to
/// on the wire (`nvidia/nemotron-3-ultra-550b-a55b:free`). They differ on
/// purpose: the advertised id must match the `or-` routing rule
/// (docs/openrouter/spec.md §R2) so Claude Code's model picker produces
/// something that actually routes to this group, while the wire slug is
/// whatever OpenRouter calls the model.
///
/// This table is a CONVENIENCE layer, not a gate — `or-<vendor>/<slug>` passes
/// through verbatim for the ~400 models not listed here (spec §R3 step 3).
///
/// Tuple = (advertised id, upstream slug, display name, max_context, efforts).
/// Every value is from the live `GET /api/v1/models` probe on 2026-08-21.
/// Retired 2026-11-18 (#243): `or-ox-alpha` (`stealth/ox-alpha`, the old
/// default pin), `or-glm-5.2` (`z-ai/glm-5.2:free`), `or-laguna-s-2.1`
/// (`poolside/laguna-s-2.1:free`) and `or-gpt-oss-20b`
/// (`openai/gpt-oss-20b:free`) had 0 endpoints on 2026-11-10 and were gone
/// from `GET /api/v1/models` on 2026-11-18. Retired 2026-12-13:
/// `or-dots-3-note` (`dots-studio/dots-3-note-preview:free`, gone before its
/// 2026-12-31 `expiration_date`) and `or-north-mini-code`
/// (`cohere/north-mini-code:free`) — neither listed in `GET /api/v1/models`,
/// 0 endpoints. The other four rows were live and free that day.
pub(crate) const OPENROUTER_MODELS: &[(&str, &str, &str, u64, &[&str])] = &[
    (
        "or-free",
        "openrouter/free",
        "OpenRouter Free Models Router",
        200_000,
        OR_EFFORTS_NONE,
    ),
    (
        "or-nemotron-3-ultra",
        "nvidia/nemotron-3-ultra-550b-a55b:free",
        "NVIDIA Nemotron 3 Ultra (free)",
        1_000_000,
        OR_EFFORTS_NEMOTRON_ULTRA,
    ),
    (
        "or-nemotron-3.5-lightning",
        "nvidia/nemotron-3.5-lightning:free",
        "NVIDIA Nemotron 3.5 Lightning (free)",
        1_000_000,
        OR_EFFORTS_NONE,
    ),
    (
        "or-gemma-4-31b",
        "google/gemma-4-31b-it:free",
        "Google Gemma 4 31B (free)",
        262_144,
        OR_EFFORTS_NONE,
    ),
];

/// Context window of every curated gemini row but one (ai.google.dev /
/// aistudio.google.com model pages: 3.8 Flash 1,048,576 in; Argon, Carbon,
/// Hydrogen and Neon 1,048,576 unified).
const GEMINI_CONTEXT: u64 = 1_048_576;

/// Context window of every `gemini-4-neon-<level>` row: the Antigravity models
/// page (https://antigravity.google/docs/models, read 2026-11-21) gives Neon
/// "Up to 512K tokens" on that backend, while the API page says 1,048,576.
/// The rows carry the window the serving backend publishes.
const GEMINI_4_NEON_CONTEXT: u64 = 524_288;

/// Context window of every `gemini-helium-<level>` row, the Neon precedent:
/// the Antigravity models page (https://antigravity.google/docs/models, read
/// 2026-12-22) gives Gemini Helium "Up to 512K tokens", while the API model
/// page (https://aistudio.google.com/docs/models/gemini-helium) gives
/// 1,048,576 unified.
const GEMINI_HELIUM_CONTEXT: u64 = 524_288;

/// The curated gemini catalog (docs/gemini/spec.md §R7). Tuple = (id,
/// aliases, display name, context window). Every row is group `gemini`.
///
/// Every gemini row names its thinking level in its id, the way the
/// Antigravity backend serves the model and its own picker lists it
/// (`gemini-3.8-flash-high`, `gemini-4-neon-xhigh`): the effort choice IS the
/// row, so every gemini row has an empty effort menu ([`GEMINI_EFFORTS`]).
/// The level rows of each family are exactly the provider's family table
/// ([`crate::provider::gemini::family_levels`], locked by a test). A bare
/// family id (`gemini-4-neon`, `gemini-3.8-flash`) is not a row; the provider
/// still accepts it and picks the level from the client effort.
///
/// `gemini` and the five Gemini 4 aliases are fixed ids, never moved by an
/// effort, each on its model's `-high` row: `neon` / `helium` / `hydrogen` /
/// `argon` / `carbon` on their own model (`helium` since 2026-12-22), and
/// `gemini` on Helium with `helium`. `gemini` was the Flash `[1m]` twin until
/// 2026-12-27 (#348): Google lists Gemini 3.8 Flash for Enterprise plans only
/// (the owner's Plus account answered 404 on it), and Helium for every plan,
/// as the default model for Free, Plus and Pro trials.
/// `gemini-3.8-flash` is listed as an alias of the Flash twin, but it is
/// the bare Flash family first, so a request naming it takes the client
/// effort (`gemini-3.8-flash` + `low` → `gemini-3.8-flash-low`).
/// Gemini 4 (Helium included) has no `[1m]` twins (Antigravity has none, Claude Code cannot
/// select gemini, and Codex and agy read `max_context`). The provider strips
/// one trailing `[1m]` before the request leaves llmux, so a Flash twin and
/// its base row reach Cloud Code as the same upstream id.
pub(crate) const GEMINI_MODELS: &[(&str, &[&str], &str, u64)] = &[
    (
        "gemini-3.8-flash-high[1m]",
        &["gemini-3.8-flash"],
        "Gemini 3.8 Flash (High) [1M]",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-3.8-flash-high",
        &[],
        "Gemini 3.8 Flash (High)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-3.8-flash-medium[1m]",
        &[],
        "Gemini 3.8 Flash (Medium) [1M]",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-3.8-flash-medium",
        &[],
        "Gemini 3.8 Flash (Medium)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-3.8-flash-low[1m]",
        &[],
        "Gemini 3.8 Flash (Low) [1M]",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-3.8-flash-low",
        &[],
        "Gemini 3.8 Flash (Low)",
        GEMINI_CONTEXT,
    ),
    // Gemini 4: one row per thinking-level id, the way Antigravity's own
    // picker lists them (owner instruction 2026-11-21: the effort choice is
    // the model id). High first, then XHigh where the family serves it, then
    // Medium and Low. No `[1m]` twins.
    (
        "gemini-4-neon-high",
        &["neon"],
        "Gemini 4 Neon (High)",
        GEMINI_4_NEON_CONTEXT,
    ),
    (
        "gemini-4-neon-xhigh",
        &[],
        "Gemini 4 Neon (XHigh)",
        GEMINI_4_NEON_CONTEXT,
    ),
    (
        "gemini-4-neon-medium",
        &[],
        "Gemini 4 Neon (Medium)",
        GEMINI_4_NEON_CONTEXT,
    ),
    (
        "gemini-4-neon-low",
        &[],
        "Gemini 4 Neon (Low)",
        GEMINI_4_NEON_CONTEXT,
    ),
    // Gemini Helium (GA 2026-12-18, "Google's successor to Gemini
    // Hydrogen"; API id `gemini-helium`, no "4" in it, but filed under
    // Gemini 4 on the models and deprecations pages). Antigravity serves it
    // on every plan as `gemini-helium-{xhigh,high,medium,low}` (no
    // `minimal`), labels "Gemini Helium (XHigh)" … "(Low)", default High —
    // the `agy models` sample and https://antigravity.google/docs/models,
    // read 2026-12-22. A new family, so its own alias, `helium`; its High
    // row also owns `gemini` since 2026-12-27 (#348).
    (
        "gemini-helium-high",
        &["gemini", "helium"],
        "Gemini Helium (High)",
        GEMINI_HELIUM_CONTEXT,
    ),
    (
        "gemini-helium-xhigh",
        &[],
        "Gemini Helium (XHigh)",
        GEMINI_HELIUM_CONTEXT,
    ),
    (
        "gemini-helium-medium",
        &[],
        "Gemini Helium (Medium)",
        GEMINI_HELIUM_CONTEXT,
    ),
    (
        "gemini-helium-low",
        &[],
        "Gemini Helium (Low)",
        GEMINI_HELIUM_CONTEXT,
    ),
    (
        "gemini-4-hydrogen-high",
        &["hydrogen"],
        "Gemini 4 Hydrogen (High)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-hydrogen-xhigh",
        &[],
        "Gemini 4 Hydrogen (XHigh)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-hydrogen-medium",
        &[],
        "Gemini 4 Hydrogen (Medium)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-hydrogen-low",
        &[],
        "Gemini 4 Hydrogen (Low)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-argon-high",
        &["argon"],
        "Gemini 4 Argon (High)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-argon-medium",
        &[],
        "Gemini 4 Argon (Medium)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-argon-low",
        &[],
        "Gemini 4 Argon (Low)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-carbon-high",
        &["carbon"],
        "Gemini 4 Carbon (High)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-carbon-medium",
        &[],
        "Gemini 4 Carbon (Medium)",
        GEMINI_CONTEXT,
    ),
    (
        "gemini-4-carbon-low",
        &[],
        "Gemini 4 Carbon (Low)",
        GEMINI_CONTEXT,
    ),
];

/// The [`GEMINI_MODELS`] row advertising `alias`, if any. `alias` must
/// already be the lookup form (trimmed, ASCII-lowercased, no `[1m]`); the
/// gemini provider resolves its aliases here, so a row added to the table
/// carries its aliases automatically.
pub(crate) fn gemini_alias_owner(alias: &str) -> Option<&'static str> {
    GEMINI_MODELS
        .iter()
        .find(|(_, aliases, ..)| aliases.contains(&alias))
        .map(|&(id, ..)| id)
}

/// The catalog row a bare gemini family id stands for when no effort picks
/// its level: `gemini-4-neon`, `gemini-4-neon[1m]`, `GEMINI-4-NEON` →
/// `gemini-4-neon-high` — the level the provider sends for a bare family
/// without an effort ([`crate::provider::gemini::family_levels`]). For a
/// start / default model (`agy.default_model`, a Codex launch default)
/// persisted before the Gemini 4 rows became level ids: matched against the
/// catalog as it is, such a name finds no row. `None` for anything else, a
/// level id or an alias included.
pub(crate) fn gemini_family_default_row(id: &str) -> Option<&'static str> {
    let base = id.trim().to_ascii_lowercase();
    let base = base.strip_suffix("[1m]").unwrap_or(&base);
    crate::provider::gemini::family_levels(base)?;
    let level_row = format!("{base}-high");
    GEMINI_MODELS
        .iter()
        .find(|(row, ..)| *row == level_row)
        .map(|&(row, ..)| row)
}

/// Whether `id` (lookup form, as for [`gemini_alias_owner`]) is a curated
/// gemini row id.
pub(crate) fn is_gemini_row(id: &str) -> bool {
    GEMINI_MODELS.iter().any(|(row, ..)| *row == id)
}

/// The default OpenRouter pin — the wire slug the bare `or` alias resolves to.
/// SSOT for BOTH `config::schema::default_openrouter_model` (what a fresh
/// config writes) and `provider::openrouter::OPENROUTER_DEFAULT_MODEL` (what
/// the provider exports); it lives here because [`OPENROUTER_MODELS`] is
/// already the model SSOT and two literal copies would drift silently — a
/// config advertising one pin while the provider resolved another.
///
/// Re-pinned 2026-11-18 (#243) from `stealth/ox-alpha`, which OpenRouter no
/// longer serves, to the `or-nemotron-3-ultra` row: free, live since
/// 2026-06, 1 endpoint and a 1,000,000-token window on the 2026-11-18 probe.
/// Unlike the grok default-pin roll, a config file that still names a
/// RETIRED slug ([`RETIRED_OPENROUTER_SLUGS`]) is moved to this pin at load
/// (`crate::config::load_path`): every pre-roll config serialized
/// `stealth/ox-alpha` as its default, and a slug OpenRouter no longer serves
/// can only fail. Any live slug an operator chose is kept verbatim.
pub(crate) const OPENROUTER_DEFAULT_PIN: &str = "nvidia/nemotron-3-ultra-550b-a55b:free";

/// Upstream slugs of the curated free rows retired from
/// [`OPENROUTER_MODELS`]: four on 2026-11-18 (#243: 0 endpoints, gone from
/// `GET /api/v1/models`) and two on 2026-12-13 (same finding). Two readers: pricing keeps them at $0, because
/// requests recorded while they were served were free and accounting never
/// follows a catalog change; config load moves a persisted
/// `openrouter.default_model` naming one of them to [`OPENROUTER_DEFAULT_PIN`].
pub(crate) const RETIRED_OPENROUTER_SLUGS: &[&str] = &[
    "stealth/ox-alpha",
    "z-ai/glm-5.2:free",
    "poolside/laguna-s-2.1:free",
    "openai/gpt-oss-20b:free",
    "dots-studio/dots-3-note-preview:free",
    "cohere/north-mini-code:free",
];

/// The advertised ids of the retired rows, in [`RETIRED_OPENROUTER_SLUGS`]
/// order. A pin may be written in either spelling (`provider::openrouter`
/// accepts both), so the config migration matches both.
const RETIRED_OPENROUTER_IDS: &[&str] = &[
    "or-ox-alpha",
    "or-glm-5.2",
    "or-laguna-s-2.1",
    "or-gpt-oss-20b",
    "or-dots-3-note",
    "or-north-mini-code",
];

/// Whether a persisted `openrouter.default_model` names a retired row, read
/// the way the provider reads a pin: trimmed, case-insensitive, as the wire
/// slug or the advertised id.
pub(crate) fn is_retired_openrouter_pin(pin: &str) -> bool {
    let pin = pin.trim().to_ascii_lowercase();
    RETIRED_OPENROUTER_SLUGS.contains(&pin.as_str())
        || RETIRED_OPENROUTER_IDS.contains(&pin.as_str())
}

/// Resolve a curated OpenRouter advertised id (`or-nemotron-3-ultra`) to its
/// upstream slug (`nvidia/nemotron-3-ultra-550b-a55b:free`), or `None` when
/// it is not curated — the provider then applies the verbatim-passthrough
/// rules of spec §R3.
///
/// Trimmed and ASCII-lowercased before matching, matching the classifier's
/// normalization so an id that ROUTES here also RESOLVES here.
pub(crate) fn resolve_openrouter_alias(model: &str) -> Option<&'static str> {
    let needle = model.trim().to_ascii_lowercase();
    OPENROUTER_MODELS
        .iter()
        .find(|(id, ..)| *id == needle.as_str())
        .map(|&(_, slug, ..)| slug)
}

/// Resolve a curated claude ALIAS (`opus`, `opus-5`, `sonnet`, `haiku`, …) to
/// its catalog id, or `None` when `model` is not an alias (a real id, or any
/// foreign slug — those must pass through untouched). Trimmed and
/// ASCII-lowercased before matching. [`CLAUDE_MODELS`] is the only mapping
/// source, so a new curated row carries its aliases automatically.
///
/// Aliases ONLY: a superseded id ([`SUPERSEDED_CLAUDE_IDS`]) is NOT resolved
/// here — [`crate::provider::anthropic`] applies
/// [`resolve_superseded_claude_id`] separately, and only on bodies that float.
///
/// A trailing `[1m]` is stripped from the NEEDLE before the lookup, because
/// the client may attach the context suffix to an alias (`fable[1m]`,
/// `opus[1m]`) exactly as it does to an id. Alias resolution runs before the
/// suffix strip in [`crate::provider::anthropic`]'s `normalize_body`, so
/// without this a suffixed alias missed the table, then lost its suffix, and a
/// bare `fable`/`opus` reached api.anthropic.com and 404'd.
/// The strip is syntactic; each resolved model's advertised context limit
/// still applies. `haiku[1m]` resolves to `claude-haiku-5-5[1m]`.
///
/// Two consumers must agree on this, which is why it lives here rather than in
/// either of them: `provider::anthropic` rewrites the outbound `model` so the
/// alias `/models` advertises is honored upstream, and `tui::activity`'s
/// `normalize_model` applies the same mapping so usage and pricing are booked
/// against the id that actually served the request.
pub(crate) fn resolve_claude_alias(model: &str) -> Option<&'static str> {
    alias_owner(&claude_needle(model))
}

/// The id that serves a SUPERSEDED claude id ([`SUPERSEDED_CLAUDE_IDS`]) when
/// it floats: the current owner of its family alias. Matches the exact id or
/// the id plus a `-YYYYMMDD` date suffix of exactly 8 ASCII digits
/// (`claude-haiku-4-5`, `claude-haiku-4-5-20251001` → the `haiku` owner,
/// `claude-haiku-5-5[1m]`), trimmed, ASCII-lowercased and with one trailing
/// `[1m]` stripped, like the alias lookup. Anything else that merely shares
/// the prefix (`claude-haiku-4-50`, `claude-haiku-4-5-foo`) is `None`. Whether
/// a given request floats is the caller's decision (see the table's doc).
pub(crate) fn resolve_superseded_claude_id(model: &str) -> Option<&'static str> {
    let needle = claude_needle(model);
    SUPERSEDED_CLAUDE_IDS
        .iter()
        .find(|(id, _)| is_id_or_dated(&needle, id))
        .and_then(|&(_, alias)| alias_owner(alias))
}

/// Claude models that cannot turn thinking off. Sonnet 5.6 answers 400
/// ("Thinking can't be disabled") to `thinking: {type: "disabled"}` and to
/// `{type: "between_tools"}`, and Anthropic's migration guide replaces
/// thinking off with adaptive thinking at `low` effort
/// (https://platform.claude.com/docs/en/models/sonnet-5-6/whats-new-sonnet-5-6,
/// read 2026-12-22). Opus 5.6 too, by measurement: raw `/v1/messages`
/// through the daemon on the owner's Mac, 2026-12-22, got 400 for
/// `between_tools` on Opus 5.6 and Sonnet 5.6 ("thinking.type.between_tools
/// is not supported for this model") and 200 on Sonnet 5.5
/// (https://github.com/2lab-ai/llmux/pull/393#issuecomment-7939028944).
/// The same probes got 400 for `disabled` on every current id tried, Opus
/// 5.5 and Fable 5.2 included; those are not listed here (a separate change).
const THINKING_ALWAYS_ON: &[&str] = &["claude-sonnet-5-6", "claude-opus-5-6"];

/// Whether `model` names a Claude model that cannot turn thinking off
/// ([`THINKING_ALWAYS_ON`]) — the one definition behind both Claude paths:
/// `provider::anthropic::keep_thinking_on` turns an explicit thinking off
/// into adaptive thinking on the native Messages path and in
/// `proxy::forward`'s Agent SDK shaping, which also maps a client's `none`
/// effort to adaptive at `low` and hands the bridge
/// (`bridge/claude-agent.mjs`) the `_llmux_thinking_always_on` hint so its
/// own thinking-off default does the same. A curated alias is resolved first
/// (`sonnet` / `opus` → the 5.6 models since 2026-12-22), then the needle is trimmed, lowercased and stripped of one
/// `[1m]`; the id itself or a dated `-YYYYMMDD` snapshot spelling matches,
/// a look-alike (`claude-sonnet-5-60`, `claude-sonnet-5-6x`) does not.
pub(crate) fn claude_thinking_always_on(model: &str) -> bool {
    names_one_of(model, THINKING_ALWAYS_ON)
}

/// Claude models whose requests go back to the account that produced their
/// thinking blocks (issue #392), each with the models of this list whose
/// blocks it can read. On any other account the API drops those blocks with
/// no error and the model answers without its earlier reasoning; a block of a
/// model it cannot read is dropped on every account
/// (https://platform.claude.com/docs/en/build-with-claude/preserved-thinking,
/// "Accounts and cloud platforms" and the model table, read 2026-12-22). That
/// page also ties Fable 5.2, Mythos 5.2, Sonnet 5.5 and Haiku 5.5 blocks to
/// an account. They are NOT listed here: keeping a conversation on its
/// account gives up the scheduler's freedom to spend quota that is about to
/// reset, and that trade was decided for the 5.6 models only.
const REASONING_KEPT_ON_ACCOUNT: &[(&str, &[&str])] = &[
    ("claude-opus-5-6", &["claude-opus-5-6", "claude-sonnet-5-6"]),
    ("claude-sonnet-5-6", &["claude-sonnet-5-6"]),
];

/// The [`REASONING_KEPT_ON_ACCOUNT`] row `model` names, if any: its id and
/// the models whose blocks it can read. Aliases, `[1m]` and dated spellings
/// match as in [`claude_thinking_always_on`].
pub(crate) fn claude_reasoning_kept_on_account(
    model: &str,
) -> Option<(&'static str, &'static [&'static str])> {
    REASONING_KEPT_ON_ACCOUNT
        .iter()
        .find(|(id, _)| names_one_of(model, &[id]))
        .copied()
}

/// Whether `model`, with a curated alias resolved first, names one of `ids`:
/// the id itself or a dated snapshot of it, with or without `[1m]`.
fn names_one_of(model: &str, ids: &[&str]) -> bool {
    let needle = claude_needle(resolve_claude_alias(model).unwrap_or(model));
    ids.iter().any(|id| is_id_or_dated(&needle, id))
}

/// The lookup form of a client model string: trimmed, ASCII-lowercased, one
/// trailing `[1m]` stripped.
fn claude_needle(model: &str) -> String {
    let needle = model.trim().to_ascii_lowercase();
    match needle.strip_suffix("[1m]") {
        Some(base) => base.to_string(),
        None => needle,
    }
}

/// The [`CLAUDE_MODELS`] id advertising `alias`, if any.
fn alias_owner(alias: &str) -> Option<&'static str> {
    CLAUDE_MODELS
        .iter()
        .find(|(_, aliases, _, _)| aliases.contains(&alias))
        .map(|&(id, _, _, _)| id)
}

/// `needle` is `id` itself or `id-YYYYMMDD` (a dated snapshot spelling such
/// as `claude-haiku-4-5-20251001`): the `-` plus exactly 8 ASCII digits is the
/// version boundary, so `claude-haiku-4-50` / `claude-haiku-4-5-` /
/// `claude-haiku-4-5-foo` / a 7- or 9-digit tail stay unmatched.
fn is_id_or_dated(needle: &str, id: &str) -> bool {
    match needle.strip_prefix(id) {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix('-')
            .is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// The known model catalog in canonical group order
/// (`claude < codex < grok < openrouter < gemini`).
/// `grok_pin` / `codex_pin` are the live provider model slugs; the entry whose
/// id equals `grok_pin` additionally advertises the `"grok"` family alias. The
/// match is on the FULL id: a `[1m]` twin is never preferred over the base row
/// its pin names, but pinning the suffixed id itself does put the alias on the
/// twin (see [`GROK_MODELS`]).
///
/// The curated grok set is [`GROK_MODELS`] (`grok-4.7`, its opt-in
/// `grok-4.7[1m]` twin, `grok-4.6`, `grok-4.5`); when
/// `grok_pin` matches NO curated id (a config can pin ANY `grok-*` slug,
/// e.g. `grok-4.3`), a synthesized row is appended after the curated
/// grok entries so the `"grok"` alias always has an owner: id = the pin, name =
/// the pin verbatim, efforts from the thinking-level lookup (else empty),
/// context null. `codex_pin` is unused for aliasing (a model-less codex request
/// uses the pin directly, which is not an alias) — accepted for symmetry /
/// future use.
pub fn catalog(grok_pin: &str, _codex_pin: &str, openrouter_pin: &str) -> Vec<ModelEntry> {
    let mut entries = Vec::new();

    // ---- claude (user-curated 2026-07-27) ----
    for &(id, aliases, name, ctx) in CLAUDE_MODELS {
        entries.push(ModelEntry {
            id: Cow::Borrowed(id),
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
            name: Cow::Borrowed(name),
            efforts: claude_efforts(id),
            max_context: Some(ctx),
            group: "claude",
            input_modalities: TEXT_IMAGE,
        });
    }

    // ---- codex ----
    // Newest generation first. `gpt-6-astra` (openai/codex models.json,
    // fetched 2026-09-07) shipped as a single tier — there is no
    // gpt-6-sol/terra/luna — so it owned the bare `astra` and owns the bare
    // `gpt-6` alias the way gpt-5.6-sol owns `gpt-5.6`. Deliberate asymmetry
    // with the sol/terra/luna rows: on astra those bare aliases sit on the
    // `[1m]` TWIN rather than the base row, so `astra` and `gpt-6.3` (on
    // `gpt-6.3-astra[1m]` since 2026-12-13) and `gpt-6` (on
    // `gpt-6-astra[1m]`) RESOLVE to a 1M row — i.e. to that row's upstream slug and to the
    // 1_000_000 this catalog advertises for it (OpenAI's published
    // ~1,050,000) — while the explicit base ids (no aliases) pick the
    // openai/codex catalog's 272,000. That is a catalog fact, NOT a
    // client-window fact: Claude Code sizes its own readout off the SUBMITTED
    // id, and an id it does not know (a bare `astra` / `gpt-6`) gets its
    // unknown-id assumption (200k before Claude Code 2.1.323, 1M since). On
    // an older client only a `[1m]`-suffixed submission (`astra[1m]`, or
    // picking the `[1M]` picker row) moves the client-side denominator. The
    // provider strips one trailing `[1m]` before the request leaves llmux, so
    // bare and suffixed aliases reach the codex backend as the same upstream
    // slug (`gpt-6.3-astra` / `gpt-6-astra`) — the split is a client-side
    // context denominator, not two upstream models.
    //
    // The `[1m]` rows mirror the claude convention: a client-side
    // context-denominator opt-in that the provider strips before the request
    // leaves llmux. 1_000_000 is advertised on the strength of OpenAI's
    // PUBLISHED 1,050,000 total window for the gpt-5.6 family; the 2026-08-21
    // probes against the ChatGPT-account backend corroborate it but do not by
    // themselves establish it per model. Those probes are sol-specific where
    // they are strong — `gpt-5.6-sol` accepted 910,229 input tokens and was
    // rejected at ~936k ("Your input exceeds the context window of this
    // model") — while `gpt-5.6-terra` was only probed to 555,029 accepted,
    // with no upper bound found; terra rides the family figure. The base rows
    // keep the openai/codex catalog's `context_window` (272,000 on most rows,
    // re-read 2026-10-08; 500,000 where models.json says so), client
    // metadata rather than a measured backend limit (the Claude base rows
    // advertise 1,000,000 like their `[1m]` twins since 2026-12-13, see
    // [`CLAUDE_MODELS`]). No `gpt-5.6-luna[1m]` (luna still 404s upstream).
    // For the sol/terra/luna rows aliases stay
    // on the base row — a suffix is an explicit opt-in, never something an
    // alias silently picks; astra is the exception noted above.
    // The astra `[1m]` rows ride OpenAI's published 1,050,000 window; unlike
    // the 5.6 rows they have NOT been probed through the daemon. The Codex
    // models page caps `model_context_window` at 872,000 in Codex ("The
    // setting supports up to 872,000 tokens for either model" — 6.3 Astra
    // and 6.2 Sol, read 2026-12-13; it said "up to 1 million tokens" for the
    // 6.2 pair on 2026-12-08); the twins keep the API's 1,050,000 as
    // 1_000_000.
    //
    // Generation 6.3 (openai/codex models.json @ 219674a394f6, "Add GPT-6.3
    // Astra to the Codex model catalogs", committed 2026-12-11, fetched
    // 2026-12-13; released 2026-12-11, minimal client 0.177.0, low..ultra
    // plus `persistent` (sent as `disabled`, #349), default low, priority 1 — the
    // new bundled Codex default; ChatGPT sign-in rolls out in stages to
    // Plus / Pro / Business / Enterprise / Edu). It ships ONLY Astra, so
    // `astra` MOVED here from `gpt-6.2-astra[1m]` on 2026-12-13 and the bare
    // `gpt-6.3` generation id sits beside it on the twin (the `gpt-6` /
    // `gpt-6-astra[1m]` arrangement). `sol`, `terra` and `luna` have no 6.3
    // tier and stay put. models.json gives context_window 272000
    // (max_context_window 872000): the base row carries 272000, the twin
    // OpenAI's published 1,050,000 as 1_000_000. Not probed through the
    // daemon (sweep 2026-12-13).
    entries.push(codex_entry(
        "gpt-6.3-astra[1m]",
        "GPT-6.3-Astra [1M]",
        CODEX_EFFORTS_PERSISTENT,
        Some(1_000_000),
        vec!["astra".into(), "gpt-6.3".into()],
    ));
    entries.push(codex_entry(
        "gpt-6.3-astra",
        "GPT-6.3-Astra",
        CODEX_EFFORTS_PERSISTENT,
        Some(272_000),
        Vec::new(),
    ));
    // Generation 6.2 (openai/codex models.json @ 6c0cee502d21, "Add GPT-6.2
    // Sol and Astra", committed 2026-11-17, fetched 2026-11-18; both released
    // 2026-11-17, minimal client 0.166.0, low..ultra, default low). Sol is
    // catalog priority 1, astra priority 2 (2 and 3 since 219674a). `sol`
    // MOVED here from `gpt-6.1-sol` and `astra` from `gpt-6-astra[1m]` on
    // 2026-11-18 (`astra` moved on to `gpt-6.3-astra[1m]` on 2026-12-13) —
    // the family aliases float to the newest generation of the variant; the
    // bare `gpt-6.2` generation id resolves to its flagship, sol. Generation
    // 6.2 has no terra or luna tier, so `terra` / `luna` stay put.
    // models.json gives context_window 500000 for sol and 272000 for astra
    // (both max_context_window 872000); the Codex models page caps
    // `model_context_window` at 872,000 (see above). Base rows carry the models.json figure,
    // twins OpenAI's published 1,050,000 as 1_000_000. Before these rows the
    // ids were not passthrough slugs: a 2026-11-18 probe through the daemon
    // asked for `gpt-6.2-sol` and was served by the pin, `gpt-6-astra`.
    entries.push(codex_entry(
        "gpt-6.2-sol[1m]",
        "GPT-6.2-Sol [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-6.2-sol",
        "GPT-6.2-Sol",
        CODEX_EFFORTS_FULL,
        Some(500_000),
        vec!["sol".into(), "gpt-6.2".into()],
    ));
    entries.push(codex_entry(
        "gpt-6.2-astra[1m]",
        "GPT-6.2-Astra [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        // `astra` moved to gpt-6.3-astra[1m] (2026-12-13).
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-6.2-astra",
        "GPT-6.2-Astra",
        CODEX_EFFORTS_FULL,
        Some(272_000),
        Vec::new(),
    ));
    // Generation 6.1 (openai/codex models.json @ d63a9b83, fetched
    // 2026-10-06; `gpt-6.1-sol` released 2026-09-29). `sol` owned this row
    // from 2026-10-06 (moved off `gpt-5.6-sol`) until 2026-11-18 (moved to
    // `gpt-6.2-sol`); the bare `gpt-6.1` generation id still resolves to its
    // flagship, sol (terra is the 6.1 mid tier since 2026-10-26). Same
    // base/[1m] split as the other codex rows: the base row carries the
    // models.json context_window — 272000 until commit 6c0cee502d21
    // (2026-11-17) raised it to 500000, which the Codex models page confirms
    // ("GPT-6.1 Sol uses a default context window of 500,000 tokens in
    // Codex", read 2026-11-18) — and the twin OpenAI's published 1M.
    entries.push(codex_entry(
        "gpt-6.1-sol[1m]",
        "GPT-6.1-Sol [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-6.1-sol",
        "GPT-6.1-Sol",
        CODEX_EFFORTS_FULL,
        Some(500_000),
        // `sol` moved to gpt-6.2-sol (2026-11-18).
        vec!["gpt-6.1".into()],
    ));
    // `gpt-6.1-terra` (released 2026-10-26; openai/codex models.json @
    // caae161dd0c8, entry added in commit 126a0ee92ed2: low..ultra, default
    // low, minimal client 0.153.0). `terra` MOVED here from `gpt-5.6-terra`
    // on 2026-11-10 — generation 6.1 now ships the variant (6.2 has none).
    // Same base/[1m] split; this models.json entry lists context_window
    // 500000 (max_context_window 872000), so the base row carries 500_000;
    // the twin carries OpenAI's published 1,050,000 as 1_000_000.
    entries.push(codex_entry(
        "gpt-6.1-terra[1m]",
        "GPT-6.1-Terra [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-6.1-terra",
        "GPT-6.1-Terra",
        CODEX_EFFORTS_FULL,
        Some(500_000),
        vec!["terra".into()],
    ));
    entries.push(codex_entry(
        "gpt-6-astra[1m]",
        "GPT-6-Astra [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        // `astra` moved to gpt-6.2-astra[1m] (2026-11-18), then to
        // gpt-6.3-astra[1m] (2026-12-13); the bare gpt-6 generation id still
        // names this flagship.
        vec!["gpt-6".into()],
    ));
    entries.push(codex_entry(
        "gpt-6-astra",
        "GPT-6-Astra",
        CODEX_EFFORTS_FULL,
        Some(272_000),
        Vec::new(),
    ));
    // Generation 6 grew sol/luna tiers on 2026-09-22 (models.json PR #47332;
    // the "single tier" note above predates them). `gpt-6-sol` supports
    // low..ultra, `gpt-6-luna` low..max (no ultra). `luna` MOVED here from
    // `gpt-5.6-luna` on 2026-10-06. Generation 6 has no terra tier; `terra`
    // stayed on 5.6 until generation 6.1 shipped one (moved to
    // `gpt-6.1-terra` on 2026-11-10). Base rows = models.json 272000, twins =
    // published 1M.
    entries.push(codex_entry(
        "gpt-6-sol[1m]",
        "GPT-6-Sol [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-6-sol",
        "GPT-6-Sol",
        CODEX_EFFORTS_FULL,
        Some(272_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-6-luna[1m]",
        "GPT-6-Luna [1M]",
        CODEX_EFFORTS_LUNA,
        Some(1_000_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-6-luna",
        "GPT-6-Luna",
        CODEX_EFFORTS_LUNA,
        Some(272_000),
        vec!["luna".into()],
    ));
    entries.push(codex_entry(
        "gpt-5.6-sol[1m]",
        "GPT-5.6-Sol [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-5.6-sol",
        "GPT-5.6-Sol",
        CODEX_EFFORTS_FULL,
        Some(272_000),
        // `sol` moved to gpt-6.1-sol (2026-10-06); the bare 5.6 generation id
        // still names this flagship.
        vec!["gpt-5.6".into()],
    ));
    entries.push(codex_entry(
        "gpt-5.6-terra[1m]",
        "GPT-5.6-Terra [1M]",
        CODEX_EFFORTS_FULL,
        Some(1_000_000),
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-5.6-terra",
        "GPT-5.6-Terra",
        CODEX_EFFORTS_FULL,
        Some(272_000),
        // `terra` moved to gpt-6.1-terra (2026-11-10).
        Vec::new(),
    ));
    entries.push(codex_entry(
        "gpt-5.6-luna",
        "GPT-5.6-Luna",
        CODEX_EFFORTS_LUNA,
        Some(272_000),
        // `luna` moved to gpt-6-luna (2026-10-06).
        Vec::new(),
    ));
    // `gpt-5.5` left the catalog on 2026-11-19 (#309): the ChatGPT-account
    // backend rejects it since 2026-10-14 ("The 'gpt-5.5' model is not
    // supported when using Codex with a ChatGPT account."). It stays in the
    // codex passthrough so a request naming it fails loudly, and in pricing
    // so recorded usage keeps its rate.

    // ---- grok (curated) ----
    // The `"grok"` alias rides the pin: exactly the curated row whose id IS
    // `grok_pin` carries it, so at most one curated row owns it. The match is
    // on the FULL id, with no preference for a `[1m]` twin — deliberately
    // unlike the astra rule above. Pinning `grok-4.7` therefore leaves the
    // alias on the base row; pinning `grok-4.7[1m]` puts it on the twin, which
    // is the operator asking for that explicitly. A suffixed pin changes only
    // what this catalog ADVERTISES: the provider normalizes the pin the same
    // way it normalizes a requested id (`strip_client_context_suffix` in
    // `crate::provider::grok`), so either pin reaches xAI as `grok-4.7`.
    // Why no twin preference: not because of the client's window (a bare
    // `grok` from Claude Code is a 200k session whoever owns the alias — the
    // client sizes off the submitted id), but because ownership decides what
    // llmux ADVERTISES as the family default. Preferring the twin would make
    // the 1M-denominated id the face of the family in `/llmux/models` and the
    // picker, and Claude Code reads that id as an 800k usable budget while
    // xAI's real ceiling is 500,000. The conservative row is the better
    // default face; the twin stays an informed opt-in.
    let mut pin_owned = false;
    for &(id, name, ctx) in GROK_MODELS {
        let owns_alias = id == grok_pin;
        pin_owned |= owns_alias;
        entries.push(ModelEntry {
            id: Cow::Borrowed(id),
            aliases: if owns_alias {
                vec!["grok".to_string()]
            } else {
                Vec::new()
            },
            name: Cow::Borrowed(name),
            efforts: grok_efforts(id),
            max_context: Some(ctx),
            group: "grok",
            input_modalities: TEXT_IMAGE,
        });
    }

    // ---- grok (synthesized out-of-catalog pin) ----
    // The provider forwards any `grok-*` id verbatim, so a pin outside the
    // curated set is real and routable — give the `"grok"` alias an owner
    // rather than orphaning it. Metadata is null (unknown), effort menu from
    // the thinking-level lookup if the id happens to be a known reasoner.
    if !pin_owned {
        entries.push(ModelEntry {
            id: Cow::Owned(grok_pin.to_string()),
            aliases: vec!["grok".to_string()],
            name: Cow::Owned(grok_pin.to_string()),
            efforts: grok_efforts(grok_pin),
            max_context: None,
            group: "grok",
            input_modalities: TEXT_IMAGE,
        });
    }

    // ---- openrouter (curated free set, live probe 2026-08-21) ----
    // The bare `"or"` family alias rides the pin exactly like `"grok"` does:
    // the curated row whose UPSTREAM SLUG equals `openrouter_pin` carries it,
    // so at most one row owns it. When the pin is outside the curated set a
    // synthesized row is appended so the alias is never orphaned.
    let mut or_pin_owned = false;
    for &(id, slug, name, ctx, efforts) in OPENROUTER_MODELS {
        let owns_alias = slug == openrouter_pin;
        or_pin_owned |= owns_alias;
        entries.push(ModelEntry {
            id: Cow::Borrowed(id),
            aliases: if owns_alias {
                vec!["or".to_string()]
            } else {
                Vec::new()
            },
            name: Cow::Borrowed(name),
            efforts,
            max_context: Some(ctx),
            group: "openrouter",
            input_modalities: TEXT_IMAGE,
        });
    }
    if !or_pin_owned {
        // A config can pin ANY OpenRouter slug; advertise it under the id a
        // client can actually type (`or-<slug>`), metadata unknown.
        entries.push(ModelEntry {
            id: Cow::Owned(format!("or-{openrouter_pin}")),
            aliases: vec!["or".to_string()],
            name: Cow::Owned(openrouter_pin.to_string()),
            efforts: OR_EFFORTS_NONE,
            max_context: None,
            group: "openrouter",
            input_modalities: TEXT_ONLY,
        });
    }

    // ---- gemini (live fetchAvailableModels 2026-10-15; Gemini 4 rows
    //      2026-11-21; Gemini Helium rows 2026-12-22) ----
    // Static aliases, no pin: the bare `gemini` / `argon` / `neon` / `carbon`
    // / `hydrogen` / `helium` aliases are fixed catalog facts (spec §R7), not
    // a live config pin like `grok` / `or`.
    for &(id, aliases, name, ctx) in GEMINI_MODELS {
        entries.push(ModelEntry {
            id: Cow::Borrowed(id),
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
            name: Cow::Borrowed(name),
            efforts: GEMINI_EFFORTS,
            max_context: Some(ctx),
            group: "gemini",
            input_modalities: TEXT_IMAGE,
        });
    }

    entries
}

/// Curated picker ids only. No user-supplied pin or cache text can enter
/// the launcher header. The proxy validates the hint against the same rows.
pub(crate) static PICKER_ROWS: std::sync::LazyLock<Vec<ModelEntry>> =
    std::sync::LazyLock::new(|| {
        catalog("", "", "")
            .into_iter()
            .filter(|r| r.max_context.is_some())
            .collect()
    });

/// Session-only Codex provider header, used solely for dashboard estimates.
pub(crate) const CODEX_WINDOWS_HEADER: &str = "x-llmux-codex-windows";

/// Default and maximum from Codex 0.177.4 (models.json at 50c90d2e,
/// 2026-12-15). These are picker limits, not the public API's window.
pub(crate) fn codex_limits(base: &str) -> Option<(u64, u64)> {
    let default = match base {
        "gpt-6.2-sol" | "gpt-6.1-sol" | "gpt-6.1-terra" => 500_000,
        "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6-astra" | "gpt-6-sol" | "gpt-6-luna"
        | "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => 272_000,
        _ => return None,
    };
    Some((default, 872_000))
}

/// A base row publishes a default, not a cap. Only an unchanged known
/// default admits larger picker overrides; smaller served caps still win.
pub(crate) fn codex_picker_ceiling(id: &str, window: Option<u64>) -> Option<u64> {
    let (default, max) = codex_limits(id.strip_suffix("[1m]").unwrap_or(id))?;
    let window = window?;
    Some(if !id.ends_with("[1m]") && window == default {
        max
    } else {
        window.min(max)
    })
}

fn codex_entry(
    id: &'static str,
    name: &'static str,
    efforts: &'static [&'static str],
    max_context: Option<u64>,
    aliases: Vec<String>,
) -> ModelEntry {
    ModelEntry {
        id: Cow::Borrowed(id),
        aliases,
        name: Cow::Borrowed(name),
        efforts,
        max_context,
        group: "codex",
        input_modalities: if takes_audio(id) {
            TEXT_IMAGE_AUDIO
        } else {
            TEXT_IMAGE
        },
    }
}

/// Grok effort menu for `id`, from the provider's thinking-level table; models
/// with no thinking support get an empty menu. One trailing `[1m]` is stripped
/// first — the table is keyed by the UPSTREAM slug (the provider strips the
/// suffix before the request leaves llmux), so a `[1m]` twin row must advertise
/// its base row's menu rather than an empty one.
fn grok_efforts(id: &str) -> &'static [&'static str] {
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    crate::provider::grok::thinking_levels_catalog()
        .iter()
        .find(|(model, _)| *model == id)
        .map(|(_, levels)| *levels)
        .unwrap_or(&[])
}

/// The effort menu of every gemini row: empty, because every row names its
/// thinking level in its id (see [`GEMINI_MODELS`]).
const GEMINI_EFFORTS: &[&str] = &[];

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(entries: &'a [ModelEntry], id: &str) -> &'a ModelEntry {
        entries
            .iter()
            .find(|e| e.id == id)
            .unwrap_or_else(|| panic!("entry {id} present"))
    }

    #[test]
    fn catalog_matches_user_contract_72_entries() {
        // The pinned (curated) case: exactly 72 rows, claude ids in order.
        // 14 before the codex `[1m]` pair landed (2026-08-21); 16 before the
        // 10 curated openrouter free rows landed (2026-08-21); 26 before the
        // fable-5.1 row landed (2026-09-02); 27 before the gpt-6-astra pair
        // landed (2026-09-07); 29 before the opus-5-5 pair landed (2026-09-23);
        // 31 before the grok-4.7 row landed (2026-09-23); 32 before the
        // `grok-4.7[1m]` twin landed (2026-09-28).
        // 33 before the sonnet-5-5 pair + the gpt-6.1-sol / gpt-6-sol /
        // gpt-6-luna pairs landed (2026-10-06); 41 before Haiku 5.5 (2026-10-08);
        // 43 before the 8 gemini rows landed (2026-10-15); 50 after the
        // claude-haiku-4-5 row was retired (2026-10-23); 53 after the
        // claude-fable-5-2 row and the gpt-6.1-terra pair landed (2026-11-10);
        // still 53 after the gpt-6.2-sol / gpt-6.2-astra pairs landed (+4) and
        // the four dead openrouter rows were retired (-4, #243) on 2026-11-18;
        // 52 after the gpt-5.5 row was retired (2026-11-19, #309); 58 after
        // the Gemini 4 Neon / Carbon / Hydrogen pairs landed (2026-11-21); 64
        // after the eight Gemini 4 rows became fourteen level-id rows the same
        // day (owner instruction: the effort choice is the model id); still 64
        // after the gpt-6.3-astra pair landed (+2) and `or-dots-3-note` /
        // `or-north-mini-code` were retired (-2) on 2026-12-13; 72 after the
        // claude-opus-5-6 / claude-sonnet-5-6 pairs (+4) and the four
        // gemini-helium level rows (+4) landed on 2026-12-22.
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(entries.len(), 72);
        let claude_ids: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "claude")
            .map(|e| e.id.as_ref())
            .collect();
        assert_eq!(
            claude_ids,
            vec![
                "claude-fable-5-2[1m]",
                "claude-fable-5-1[1m]",
                "claude-fable-5[1m]",
                "claude-opus-5-6[1m]",
                "claude-opus-5-6",
                "claude-opus-5-5[1m]",
                "claude-opus-5-5",
                "claude-opus-5[1m]",
                "claude-opus-5",
                "claude-opus-4-8[1m]",
                "claude-opus-4-6[1m]",
                "claude-sonnet-5-6[1m]",
                "claude-sonnet-5-6",
                "claude-sonnet-5-5[1m]",
                "claude-sonnet-5-5",
                "claude-sonnet-5[1m]",
                "claude-sonnet-5",
                "claude-haiku-5-5[1m]",
                "claude-haiku-5-5",
            ]
        );
    }

    #[test]
    fn catalog_groups_in_canonical_order() {
        let entries = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let groups: Vec<&str> = entries.iter().map(|e| e.group).collect();
        let first_codex = groups.iter().position(|g| *g == "codex").unwrap();
        let first_grok = groups.iter().position(|g| *g == "grok").unwrap();
        let first_or = groups.iter().position(|g| *g == "openrouter").unwrap();
        let first_gemini = groups.iter().position(|g| *g == "gemini").unwrap();
        assert!(groups[..first_codex].iter().all(|g| *g == "claude"));
        assert!(groups[first_codex..first_grok]
            .iter()
            .all(|g| *g == "codex"));
        assert!(groups[first_grok..first_or].iter().all(|g| *g == "grok"));
        assert!(groups[first_or..first_gemini]
            .iter()
            .all(|g| *g == "openrouter"));
        // Gemini is appended LAST, matching its `BackendGroup` order.
        assert!(groups[first_gemini..].iter().all(|g| *g == "gemini"));
        assert_eq!(groups.len() - first_gemini, GEMINI_MODELS.len());
    }

    // ---- G16: gemini rows (docs/gemini/spec.md §R7) ----

    #[test]
    fn g16_gemini_rows_ids_names_context_and_efforts() {
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let gemini: Vec<(&str, &str, Option<u64>, &[&str])> = entries
            .iter()
            .filter(|e| e.group == "gemini")
            .map(|e| (e.id.as_ref(), e.name.as_ref(), e.max_context, e.efforts))
            .collect();
        const NONE: &[&str] = &[];
        const M1: Option<u64> = Some(1_048_576);
        const K512: Option<u64> = Some(524_288);
        assert_eq!(
            gemini,
            vec![
                (
                    "gemini-3.8-flash-high[1m]",
                    "Gemini 3.8 Flash (High) [1M]",
                    M1,
                    NONE
                ),
                ("gemini-3.8-flash-high", "Gemini 3.8 Flash (High)", M1, NONE),
                (
                    "gemini-3.8-flash-medium[1m]",
                    "Gemini 3.8 Flash (Medium) [1M]",
                    M1,
                    NONE
                ),
                (
                    "gemini-3.8-flash-medium",
                    "Gemini 3.8 Flash (Medium)",
                    M1,
                    NONE
                ),
                (
                    "gemini-3.8-flash-low[1m]",
                    "Gemini 3.8 Flash (Low) [1M]",
                    M1,
                    NONE
                ),
                ("gemini-3.8-flash-low", "Gemini 3.8 Flash (Low)", M1, NONE),
                // Antigravity models page (2026-11-21): Neon "Up to 512K" on
                // that backend. One row per level id, Antigravity's order.
                ("gemini-4-neon-high", "Gemini 4 Neon (High)", K512, NONE),
                ("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)", K512, NONE),
                ("gemini-4-neon-medium", "Gemini 4 Neon (Medium)", K512, NONE),
                ("gemini-4-neon-low", "Gemini 4 Neon (Low)", K512, NONE),
                // Gemini Helium (GA 2026-12-18): Antigravity "Up to 512K"
                // (the API gives 1,048,576), the Neon precedent; agy's labels,
                // which carry no "4".
                ("gemini-helium-high", "Gemini Helium (High)", K512, NONE),
                ("gemini-helium-xhigh", "Gemini Helium (XHigh)", K512, NONE),
                ("gemini-helium-medium", "Gemini Helium (Medium)", K512, NONE),
                ("gemini-helium-low", "Gemini Helium (Low)", K512, NONE),
                (
                    "gemini-4-hydrogen-high",
                    "Gemini 4 Hydrogen (High)",
                    M1,
                    NONE
                ),
                (
                    "gemini-4-hydrogen-xhigh",
                    "Gemini 4 Hydrogen (XHigh)",
                    M1,
                    NONE
                ),
                (
                    "gemini-4-hydrogen-medium",
                    "Gemini 4 Hydrogen (Medium)",
                    M1,
                    NONE
                ),
                ("gemini-4-hydrogen-low", "Gemini 4 Hydrogen (Low)", M1, NONE),
                ("gemini-4-argon-high", "Gemini 4 Argon (High)", M1, NONE),
                ("gemini-4-argon-medium", "Gemini 4 Argon (Medium)", M1, NONE),
                ("gemini-4-argon-low", "Gemini 4 Argon (Low)", M1, NONE),
                ("gemini-4-carbon-high", "Gemini 4 Carbon (High)", M1, NONE),
                (
                    "gemini-4-carbon-medium",
                    "Gemini 4 Carbon (Medium)",
                    M1,
                    NONE
                ),
                ("gemini-4-carbon-low", "Gemini 4 Carbon (Low)", M1, NONE),
            ]
        );
    }

    /// One table: the level rows of every family are exactly the levels the
    /// provider's family table maps an effort onto — `<family>-<level>` for
    /// each level, nothing more — and no bare family id is a row. Every
    /// gemini row carries its level in the id, so every menu is empty.
    #[test]
    fn g16_gemini_level_rows_are_the_provider_family_levels() {
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert!(entries
            .iter()
            .filter(|e| e.group == "gemini")
            .all(|e| e.efforts.is_empty()));
        for family in [
            "gemini-3.8-flash",
            "gemini-4-neon",
            "gemini-helium",
            "gemini-4-hydrogen",
            "gemini-4-argon",
            "gemini-4-carbon",
        ] {
            let levels = crate::provider::gemini::family_levels(family)
                .unwrap_or_else(|| panic!("{family} is a family"));
            let mut rows: Vec<&str> = entries
                .iter()
                .filter(|e| e.group == "gemini")
                .map(|e| e.id.strip_suffix("[1m]").unwrap_or(&e.id))
                .filter_map(|id| id.strip_prefix(family)?.strip_prefix('-'))
                .collect();
            rows.sort_unstable();
            rows.dedup();
            let mut want: Vec<&str> = levels.to_vec();
            want.sort_unstable();
            assert_eq!(rows, want, "{family}: one row per level, no more");
            assert!(!is_gemini_row(family), "{family}: the bare id is no row");
            assert!(!is_gemini_row(&format!("{family}[1m]")));
        }
        // Gemini 4 (Helium included) has no `[1m]` twins.
        assert!(!entries.iter().any(|e| (e.id.starts_with("gemini-4-")
            || e.id.starts_with("gemini-helium"))
            && e.id.ends_with("[1m]")));
    }

    /// A bare family id persisted as a default before the reshape (2026-11-21
    /// preview: `gemini-4-neon`, `gemini-4-neon[1m]`) names its `-high` row;
    /// level ids, aliases and other names are not bare families.
    #[test]
    fn g16_bare_family_defaults_name_their_high_row() {
        for (family, row) in [
            ("gemini-4-neon", "gemini-4-neon-high"),
            ("gemini-helium", "gemini-helium-high"),
            ("gemini-4-hydrogen", "gemini-4-hydrogen-high"),
            ("gemini-4-argon", "gemini-4-argon-high"),
            ("gemini-4-carbon", "gemini-4-carbon-high"),
            ("gemini-3.8-flash", "gemini-3.8-flash-high"),
        ] {
            for spelling in [
                family.to_string(),
                format!("{family}[1m]"),
                format!(" {}[1M] ", family.to_ascii_uppercase()),
            ] {
                assert_eq!(
                    gemini_family_default_row(&spelling),
                    Some(row),
                    "{spelling:?}"
                );
            }
        }
        for not_bare in [
            "gemini-4-neon-low",
            "neon",
            "gemini",
            "gemini-4-neonx",
            "gpt-6.2-sol",
        ] {
            assert_eq!(gemini_family_default_row(not_bare), None, "{not_bare}");
        }
    }

    #[test]
    fn g16_gemini_aliases_are_owned_once() {
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for (alias, owner) in [
            // `gemini` left Flash for Helium on 2026-12-27 (#348).
            ("gemini", "gemini-helium-high"),
            ("gemini-3.8-flash", "gemini-3.8-flash-high[1m]"),
            // A Gemini 4 alias is its model's High row: a fixed id.
            ("argon", "gemini-4-argon-high"),
            ("carbon", "gemini-4-carbon-high"),
            ("hydrogen", "gemini-4-hydrogen-high"),
            ("neon", "gemini-4-neon-high"),
            // Gemini Helium (2026-12-22): a new family name, not a level of
            // Hydrogen, so its own alias on its own `-high` row.
            ("helium", "gemini-helium-high"),
        ] {
            let owners: Vec<&str> = entries
                .iter()
                .filter(|e| e.aliases.iter().any(|a| a == alias))
                .map(|e| e.id.as_ref())
                .collect();
            assert_eq!(
                owners,
                vec![owner],
                "alias {alias:?} must be owned solely by {owner}"
            );
            assert_eq!(gemini_alias_owner(alias), Some(owner), "{alias}");
        }
        for no_id in ["krypton", "oxygen", "gemini-helium"] {
            assert_eq!(gemini_alias_owner(no_id), None, "{no_id}: no alias");
        }
        // Every other gemini row carries no alias.
        let owners = [
            "gemini-3.8-flash-high[1m]",
            "gemini-4-neon-high",
            "gemini-helium-high",
            "gemini-4-carbon-high",
            "gemini-4-hydrogen-high",
            "gemini-4-argon-high",
        ];
        for e in entries.iter().filter(|e| e.group == "gemini") {
            if !owners.contains(&e.id.as_ref()) {
                assert!(e.aliases.is_empty(), "{} carries no alias", e.id);
            }
        }
        // No gemini alias is also a curated id or another row's alias (that
        // would silently rewrite an explicitly chosen model).
        for &(_, aliases, ..) in GEMINI_MODELS {
            for alias in aliases {
                assert!(
                    !entries.iter().any(|e| e.id == *alias),
                    "gemini alias {alias:?} collides with a curated id"
                );
                assert_eq!(
                    entries
                        .iter()
                        .filter(|e| e.aliases.iter().any(|a| a == alias))
                        .count(),
                    1,
                    "gemini alias {alias:?} has one owner across the catalog"
                );
            }
        }
    }

    #[test]
    fn g16_gemini_entry_serializes_the_wire_contract() {
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let json = serde_json::to_string(find(&entries, "gemini-4-argon-high")).unwrap();
        assert_eq!(
            json,
            r#"{"id":"gemini-4-argon-high","aliases":["argon"],"name":"Gemini 4 Argon (High)","efforts":[],"max_context":1048576,"group":"gemini","input_modalities":["text","image"]}"#
        );
        let json = serde_json::to_string(find(&entries, "gemini-4-neon-xhigh")).unwrap();
        assert_eq!(
            json,
            r#"{"id":"gemini-4-neon-xhigh","aliases":[],"name":"Gemini 4 Neon (XHigh)","efforts":[],"max_context":524288,"group":"gemini","input_modalities":["text","image"]}"#
        );
        let json = serde_json::to_string(find(&entries, "gemini-helium-high")).unwrap();
        assert_eq!(
            json,
            r#"{"id":"gemini-helium-high","aliases":["gemini","helium"],"name":"Gemini Helium (High)","efforts":[],"max_context":524288,"group":"gemini","input_modalities":["text","image"]}"#
        );
        let json = serde_json::to_string(find(&entries, "gemini-3.8-flash-low")).unwrap();
        assert_eq!(
            json,
            r#"{"id":"gemini-3.8-flash-low","aliases":[],"name":"Gemini 3.8 Flash (Low)","efforts":[],"max_context":1048576,"group":"gemini","input_modalities":["text","image"]}"#
        );
    }

    #[test]
    fn claude_entries_carry_curated_efforts_and_context() {
        let entries = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for e in entries.iter().filter(|e| e.group == "claude") {
            if e.id == "claude-opus-4-6[1m]" {
                continue; // no xhigh: see `opus_4_6_advertises_no_xhigh`
            }
            assert_eq!(
                e.efforts,
                &["low", "medium", "high", "xhigh", "max"],
                "{}: Claude Code effort levels",
                e.id
            );
        }
        // Curated aliases and 1M-vs-standard context windows.
        // The `fable` alias MOVED off Fable 5.1 onto Fable 5.2 (2026-11-10,
        // released 2026-11-09; Claude Code 2.1.321 resolves its own `fable`
        // to claude-fable-5-2). The version alias `fable-5-1` stays on 5.1 —
        // letting it drift would be silent model substitution.
        assert_eq!(
            find(&entries, "claude-fable-5-2[1m]").aliases,
            vec!["fable", "fable-5-2"]
        );
        assert_eq!(
            find(&entries, "claude-fable-5-1[1m]").aliases,
            vec!["fable-5-1"]
        );
        // Fable 5.2 is native 1M with no 200K mode: one `[1m]` row, no bare
        // twin (the Fable 5.1 pattern).
        assert!(
            entries.iter().all(|e| e.id != "claude-fable-5-2"),
            "no bare claude-fable-5-2 twin"
        );
        // The `fable` alias MOVED off Fable 5 onto Fable 5.1 (2026-09-02, Fable
        // 5 is legacy upstream) — same regression this guards for opus-4-8: a
        // stale alias would keep bare `fable` resolving to the old model.
        assert!(find(&entries, "claude-fable-5[1m]").aliases.is_empty());
        // `opus` MOVED off opus-5-5 onto opus-5-6 (2026-12-22, released
        // 2026-12-21; Claude Code 2.1.354 resolves its own `opus` to
        // claude-opus-5-6). The version alias `opus-5-5` stays on 5.5.
        assert_eq!(
            find(&entries, "claude-opus-5-6[1m]").aliases,
            vec!["opus", "opus-5-6"]
        );
        assert!(find(&entries, "claude-opus-5-6").aliases.is_empty());
        assert_eq!(
            find(&entries, "claude-opus-5-5[1m]").aliases,
            vec!["opus-5-5"]
        );
        assert!(find(&entries, "claude-opus-5-5").aliases.is_empty());
        // The `opus` alias MOVED off opus-5 onto opus-5-5 (2026-09-23) — the
        // version-pinned `opus-5` STAYS here, because letting it drift to 5.5
        // would be silent model substitution. Same regression this guards for
        // opus-4-8: a stale alias would keep bare `opus` resolving to the old
        // model.
        assert_eq!(find(&entries, "claude-opus-5[1m]").aliases, vec!["opus-5"]);
        assert!(find(&entries, "claude-opus-5").aliases.is_empty());
        // The `opus` alias MOVED off 4.8 onto opus-5 — this emptiness is the
        // regression this test guards (a stale alias would keep bare `opus`
        // resolving to the old model).
        assert!(find(&entries, "claude-opus-4-8[1m]").aliases.is_empty());
        assert!(find(&entries, "claude-opus-4-6[1m]").aliases.is_empty());
        // `sonnet` MOVED off sonnet-5 onto sonnet-5-5 (2026-10-06), then onto
        // sonnet-5-6 (2026-12-22); the version-pinned `sonnet-5` and
        // `sonnet-5-5` stay, same contract as `opus-5`.
        assert_eq!(
            find(&entries, "claude-sonnet-5-6[1m]").aliases,
            vec!["sonnet", "sonnet-5-6"]
        );
        assert!(find(&entries, "claude-sonnet-5-6").aliases.is_empty());
        assert_eq!(
            find(&entries, "claude-sonnet-5-5[1m]").aliases,
            vec!["sonnet-5-5"]
        );
        assert!(find(&entries, "claude-sonnet-5-5").aliases.is_empty());
        assert_eq!(
            find(&entries, "claude-sonnet-5[1m]").aliases,
            vec!["sonnet-5"]
        );
        assert!(find(&entries, "claude-sonnet-5").aliases.is_empty());
        assert_eq!(
            find(&entries, "claude-haiku-5-5[1m]").aliases,
            vec!["haiku", "haiku-5-5"]
        );
        for model in ["claude-haiku-5-5", "claude-haiku-5-5[1m]"] {
            assert_eq!(find(&entries, model).max_context, Some(1_000_000));
        }
        // Retired 2026-10-23: its requests are served by the `haiku` owner, so
        // advertising the row would promise a model that is never reached.
        assert!(
            entries.iter().all(|e| e.id != "claude-haiku-4-5"),
            "the claude-haiku-4-5 row is retired"
        );
        assert_eq!(
            find(&entries, "claude-fable-5-2[1m]").max_context,
            Some(1_000_000)
        );
        assert_eq!(
            find(&entries, "claude-fable-5-2[1m]").name,
            "Claude Fable 5.2"
        );
        assert_eq!(
            find(&entries, "claude-fable-5-1[1m]").max_context,
            Some(1_000_000)
        );
        assert_eq!(
            find(&entries, "claude-fable-5[1m]").max_context,
            Some(1_000_000)
        );
        assert_eq!(
            find(&entries, "claude-opus-5-5[1m]").max_context,
            Some(1_000_000)
        );
        assert_eq!(
            find(&entries, "claude-opus-5[1m]").max_context,
            Some(1_000_000)
        );
        assert_eq!(
            find(&entries, "claude-sonnet-5[1m]").max_context,
            Some(1_000_000)
        );
        assert_eq!(
            find(&entries, "claude-sonnet-5-5[1m]").max_context,
            Some(1_000_000)
        );
        // The four bare Opus / Sonnet rows advertise 1M since 2026-12-13
        // (were 200000, measured on Claude Code 2.1.283): Anthropic publishes
        // 1M for all four, and Claude Code 2.1.285+ behind a custom
        // ANTHROPIC_BASE_URL runs them at 1M with no `[1m]` variant. The rows
        // and their display names stay; only Opus 4.6 is `[1m]`-only.
        for bare in [
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
        ] {
            let e = find(&entries, bare);
            assert_eq!(e.max_context, Some(1_000_000), "{bare}");
            assert!(e.aliases.is_empty(), "{bare} carries no alias");
        }
        assert_eq!(find(&entries, "claude-opus-5-5").name, "Claude Opus 5.5");
        assert_eq!(find(&entries, "claude-sonnet-5").name, "Claude Sonnet 5");
        // Opus 5.6 and Sonnet 5.6 (released 2026-12-21): the 5.5 shape — a
        // `[1M]` row owning the family alias plus a bare row, both 1M (the
        // models overview publishes 1,000,000 for both, and the `[1m]` suffix
        // "has no effect" on Opus 4.7+ / Sonnet 5+), the full effort menu.
        for (id, name) in [
            ("claude-opus-5-6[1m]", "Claude Opus 5.6 [1M]"),
            ("claude-opus-5-6", "Claude Opus 5.6"),
            ("claude-sonnet-5-6[1m]", "Claude Sonnet 5.6 [1M]"),
            ("claude-sonnet-5-6", "Claude Sonnet 5.6"),
        ] {
            let e = find(&entries, id);
            assert_eq!(e.name, name, "{id}");
            assert_eq!(e.max_context, Some(1_000_000), "{id}");
            assert_eq!(e.efforts, CLAUDE_EFFORTS, "{id}");
        }
        assert!(
            entries.iter().all(|e| e.id != "claude-opus-4-6"),
            "Opus 4.6 reaches 1M only through the suffix: no bare row"
        );
        // Every claude row now advertises 1M.
        assert!(entries
            .iter()
            .filter(|e| e.group == "claude")
            .all(|e| e.max_context == Some(1_000_000)));
    }

    /// Opus 4.6 has no `xhigh` level: the Claude Code 2.1.327 binary gives
    /// its record the `effort` and `max_effort` capabilities only (every
    /// other catalog row also has `xhigh_effort`), and
    /// code.claude.com/docs/en/model-config (read 2026-11-18) lists low /
    /// medium / high / max, with `xhigh` falling back to `high`.
    #[test]
    fn opus_4_6_advertises_no_xhigh() {
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(
            find(&entries, "claude-opus-4-6[1m]").efforts,
            &["low", "medium", "high", "max"]
        );
        // The neighbouring Opus rows keep the full menu.
        for id in [
            "claude-opus-4-8[1m]",
            "claude-opus-5[1m]",
            "claude-opus-5-5",
        ] {
            assert_eq!(find(&entries, id).efforts, CLAUDE_EFFORTS, "{id}");
        }
    }

    /// `CLAUDE_MODELS` is now ALSO the alias→id resolution source for
    /// [`crate::provider::anthropic`], so a duplicated alias would silently
    /// make one row unreachable (first/last match wins, depending on the
    /// resolver's scan order) — the table must keep aliases globally unique.
    #[test]
    fn claude_aliases_are_unique_across_rows() {
        let mut aliases: Vec<&str> = CLAUDE_MODELS
            .iter()
            .flat_map(|(_, aliases, _, _)| aliases.iter().copied())
            .collect();
        aliases.sort_unstable();
        for pair in aliases.windows(2) {
            assert_ne!(pair[0], pair[1], "duplicate claude alias {:?}", pair[0]);
        }
    }

    /// The companion invariant to alias uniqueness: no curated ID may ALSO be
    /// an alias. `resolve_claude_alias` deliberately returns `None` for a real
    /// id (the `[1m]` strip is a separate downstream step), and
    /// `provider::anthropic`'s `resolve_client_alias` rewrites the outbound
    /// `model` from whatever it returns — so an id captured as some other
    /// row's alias would turn an explicitly chosen model into a different one.
    /// The failure mode is SILENT model substitution, not an error, which is
    /// why it is pinned here rather than left to review.
    #[test]
    fn no_curated_id_is_also_an_alias() {
        for &(id, _, _, _) in CLAUDE_MODELS {
            assert_eq!(
                resolve_claude_alias(id),
                None,
                "curated id {id:?} is also an alias — requests for it would be \
                 silently rewritten to {:?}",
                resolve_claude_alias(id)
            );
        }
    }

    /// Table-driven: every alias of every curated row resolves to that row's
    /// id. Adding a row cannot leave this test stale — it iterates the SSOT.
    #[test]
    fn resolve_claude_alias_maps_every_curated_alias_to_its_row() {
        for &(id, aliases, _, _) in CLAUDE_MODELS {
            for alias in aliases {
                assert_eq!(
                    resolve_claude_alias(alias),
                    Some(id),
                    "alias {alias:?} must resolve to {id}"
                );
            }
        }
    }

    #[test]
    fn resolve_claude_alias_is_trimmed_and_case_insensitive() {
        assert_eq!(
            resolve_claude_alias("  OPUS  "),
            Some("claude-opus-5-6[1m]")
        );
    }

    /// The 2026-12-22 move: `opus` / `sonnet` float to the 5.6 `[1m]` rows,
    /// the new `opus-5-6` / `sonnet-5-6` sit beside them, and the 5.5
    /// version aliases stay on 5.5 (floating them would be silent
    /// substitution).
    #[test]
    fn opus_and_sonnet_float_to_5_6_and_the_5_5_version_aliases_stay() {
        for (alias, owner) in [
            ("opus", "claude-opus-5-6[1m]"),
            ("opus[1m]", "claude-opus-5-6[1m]"),
            ("opus-5-6", "claude-opus-5-6[1m]"),
            ("opus-5-5", "claude-opus-5-5[1m]"),
            ("opus-5", "claude-opus-5[1m]"),
            ("sonnet", "claude-sonnet-5-6[1m]"),
            ("SONNET[1m]", "claude-sonnet-5-6[1m]"),
            ("sonnet-5-6", "claude-sonnet-5-6[1m]"),
            ("sonnet-5-5", "claude-sonnet-5-5[1m]"),
            ("sonnet-5", "claude-sonnet-5[1m]"),
            ("fable", "claude-fable-5-2[1m]"),
            ("haiku", "claude-haiku-5-5[1m]"),
        ] {
            assert_eq!(resolve_claude_alias(alias), Some(owner), "{alias}");
        }
    }

    /// Sonnet 5.6 and Opus 5.6 cannot turn thinking off: Sonnet 5.6 answers
    /// 400 ("Thinking can't be disabled") to `thinking: {type: "disabled"}`
    /// and `{type: "between_tools"}` (whats-new-sonnet-5-6, read
    /// 2026-12-22), and live probes through the daemon the same day got 400
    /// for `between_tools` on Opus 5.6 too, 200 on Sonnet 5.5 (PR #393).
    /// Every spelling — the alias that floats onto it, `[1m]`, case, a dated
    /// snapshot — answers true; the older rows and look-alikes answer false.
    #[test]
    fn only_the_5_6_families_keep_thinking_on() {
        for model in [
            "claude-sonnet-5-6",
            "claude-sonnet-5-6[1m]",
            " CLAUDE-SONNET-5-6[1M] ",
            "claude-sonnet-5-6-20261221",
            "sonnet",
            "sonnet[1m]",
            "sonnet-5-6",
            "claude-opus-5-6",
            "claude-opus-5-6[1m]",
            "claude-opus-5-6-20261221",
            "opus",
            "opus[1m]",
            "opus-5-6",
        ] {
            assert!(claude_thinking_always_on(model), "{model:?}");
        }
        for model in [
            "claude-opus-5-5",
            "opus-5-5",
            "claude-sonnet-5-5",
            "sonnet-5-5",
            "claude-sonnet-5",
            "claude-fable-5-2",
            "claude-sonnet-5-60",
            "claude-sonnet-5-60-20261221",
            "claude-sonnet-5-6x",
            "claude-sonnet-5-6-",
            "claude-sonnet-5-6-preview",
            "claude-opus-5-60",
            "claude-opus-5-6x",
            "claude-haiku-5-5",
            "gpt-6.3-astra",
            "",
        ] {
            assert!(!claude_thinking_always_on(model), "{model:?}");
        }
    }

    /// Issue #392: only the 5.6 models keep a conversation on its account, in
    /// every spelling a client sends; the other account-bound models are
    /// scheduled as before.
    #[test]
    fn only_the_5_6_models_keep_a_conversation_on_its_account() {
        for model in [
            "opus",
            "opus[1m]",
            "sonnet",
            "claude-opus-5-6[1m]",
            "claude-sonnet-5-6",
            "claude-opus-5-6-20261221",
        ] {
            assert!(
                claude_reasoning_kept_on_account(model).is_some(),
                "{model:?}"
            );
        }
        for model in [
            "fable",
            "haiku",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-opus-5-60",
            "gpt-6.3-astra",
            "",
        ] {
            assert!(
                claude_reasoning_kept_on_account(model).is_none(),
                "{model:?}"
            );
        }
        let reads = |model| claude_reasoning_kept_on_account(model).map(|(_, reads)| reads);
        assert_eq!(
            reads("opus"),
            Some(&["claude-opus-5-6", "claude-sonnet-5-6"][..])
        );
        assert_eq!(reads("sonnet"), Some(&["claude-sonnet-5-6"][..]));
    }

    /// The client may hang the `[1m]` context suffix on an ALIAS, not just on
    /// an id. Alias resolution runs before the suffix strip in
    /// `provider::anthropic::normalize_body`, so before the needle-side strip
    /// `fable[1m]` matched no row, then lost its suffix, and a bare `fable`
    /// reached api.anthropic.com and 404'd.
    #[test]
    fn resolve_claude_alias_accepts_client_context_suffix_on_alias() {
        assert_eq!(
            resolve_claude_alias("fable[1m]"),
            Some("claude-fable-5-2[1m]")
        );
        assert_eq!(
            resolve_claude_alias("opus[1m]"),
            Some("claude-opus-5-6[1m]")
        );
        assert_eq!(
            resolve_claude_alias("  FABLE[1m] "),
            Some("claude-fable-5-2[1m]")
        );
        // The version-pinned aliases keep their own generation.
        assert_eq!(
            resolve_claude_alias("fable-5-2[1m]"),
            Some("claude-fable-5-2[1m]")
        );
        assert_eq!(
            resolve_claude_alias("fable-5-1[1m]"),
            Some("claude-fable-5-1[1m]")
        );
        // The row's own id carries no suffix — the alias still resolves.
        assert_eq!(
            resolve_claude_alias("haiku[1m]"),
            Some("claude-haiku-5-5[1m]")
        );
    }

    /// Deliberate asymmetry: a real id is NOT an alias (the `[1m]` strip is a
    /// separate downstream step), and foreign slugs must pass through
    /// untouched so non-claude routing is never rewritten.
    #[test]
    fn resolve_claude_alias_rejects_ids_and_foreign_slugs() {
        for slug in [
            "claude-fable-5-2",
            "claude-fable-5-2[1m]",
            "claude-fable-5-1[1m]",
            "claude-opus-5-6",
            "claude-opus-5-6[1m]",
            "claude-sonnet-5-6",
            "claude-sonnet-5-6[1m]",
            "claude-opus-5-5",
            "claude-opus-5-5[1m]",
            "claude-opus-5",
            "claude-opus-5[1m]",
            "claude-opus-4-8[1m]",
            "grok-4.6",
            "grok-4.5",
            "gpt-5.6-sol",
            "",
        ] {
            assert_eq!(resolve_claude_alias(slug), None, "{slug:?} is not an alias");
        }
    }

    /// User decision 2026-10-23: explicit Haiku 4.5 ids — the bare id and its
    /// `-YYYYMMDD` snapshot spelling, which Claude Code / the Agent SDK send
    /// for their built-in Haiku tier — map to the CURRENT `haiku` owner when
    /// they float. Only the exact id or id + `-` + 8 digits matches; a prefix
    /// look-alike is a different string and must stay untouched. The alias
    /// resolver (accounting) never maps them: history keeps the model that
    /// served it.
    #[test]
    fn resolve_superseded_claude_id_maps_haiku_4_5_spellings() {
        for model in [
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "  CLAUDE-HAIKU-4-5-20251001[1m] ",
            "claude-haiku-4-5[1m]",
        ] {
            assert_eq!(
                resolve_superseded_claude_id(model),
                Some("claude-haiku-5-5[1m]"),
                "{model:?} maps to the haiku owner"
            );
            assert_eq!(
                resolve_claude_alias(model),
                None,
                "{model:?} is not an alias: accounting keeps it as itself"
            );
        }
        for model in [
            "claude-haiku-4-5x",
            "claude-haiku-4-5-foo",
            "claude-haiku-4-50",
            "claude-haiku-4",
            "claude-haiku-4-5-",
            "claude-haiku-4-5-2025100",
            "claude-haiku-4-5-202510011",
        ] {
            assert_eq!(
                resolve_superseded_claude_id(model),
                None,
                "{model:?} must not match"
            );
        }
    }

    /// No advertised row may be mistaken for a superseded spelling — that
    /// would silently rewrite an explicitly chosen current model.
    #[test]
    fn no_curated_claude_id_matches_a_superseded_spelling() {
        for &(id, ..) in CLAUDE_MODELS {
            let base = id.strip_suffix("[1m]").unwrap_or(id);
            for &(superseded, _) in SUPERSEDED_CLAUDE_IDS {
                assert!(
                    !is_id_or_dated(base, superseded),
                    "curated {id:?} matches superseded {superseded:?}"
                );
            }
            assert_eq!(resolve_superseded_claude_id(id), None, "{id:?}");
        }
    }

    /// A superseded id resolves through its family alias, so that alias must
    /// have an owner (else the float silently becomes a passthrough), and a
    /// superseded id must not also be an advertised row (else `/models` would
    /// list a model whose requests are rewritten to another one).
    #[test]
    fn superseded_claude_ids_map_to_an_owned_alias_and_are_not_rows() {
        for &(superseded, alias) in SUPERSEDED_CLAUDE_IDS {
            assert!(
                CLAUDE_MODELS
                    .iter()
                    .any(|(_, aliases, _, _)| aliases.contains(&alias)),
                "{superseded:?} maps to {alias:?}, which no CLAUDE_MODELS row owns"
            );
            assert!(
                CLAUDE_MODELS.iter().all(|(id, ..)| *id != superseded),
                "superseded id {superseded:?} is still a CLAUDE_MODELS row"
            );
        }
    }

    #[test]
    fn curated_grok_rows_carry_context_and_efforts() {
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        // grok-4.7: live /v1/models probe 2026-09-23 (ctx 500000, efforts
        // xhigh/high/medium/low with default high — no `none`).
        let g47 = find(&entries, "grok-4.7");
        assert_eq!(g47.name, "Grok 4.7");
        assert_eq!(g47.max_context, Some(500_000));
        assert_eq!(g47.efforts, &["low", "medium", "high", "xhigh"]);
        // The `[1m]` twin is the SAME upstream model: xAI's real 500000 window
        // and the same effort menu (the thinking-level lookup strips the
        // suffix). Only the id/name differ, because the suffix is a Claude Code
        // context denominator, not a different model — and the NAME must keep
        // the `(500k upstream)` caveat, because Claude Code turns the `[1m]`
        // id into an 800k budget the backend will not honor. The picker row is
        // the only place a user sees that before choosing it.
        let g47_1m = find(&entries, "grok-4.7[1m]");
        assert_eq!(g47_1m.name, "Grok 4.7 [1M] (500k upstream)");
        assert_eq!(g47_1m.max_context, Some(500_000));
        assert_eq!(g47_1m.efforts, g47.efforts);
        assert_eq!(g47_1m.group, "grok");
        // Opt-in only: the twin is listed AFTER the base row, so the picker
        // offers the safe default first.
        let grok_ids: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "grok")
            .map(|e| e.id.as_ref())
            .collect();
        assert_eq!(
            grok_ids,
            vec!["grok-4.7", "grok-4.7[1m]", "grok-4.6", "grok-4.5"]
        );
        // grok-4.6: live /v1/models probe 2026-08-13 (ctx 500000).
        let g46 = find(&entries, "grok-4.6");
        assert_eq!(g46.name, "Grok 4.6");
        assert_eq!(g46.max_context, Some(500_000));
        assert_eq!(g46.efforts, &["low", "medium", "high", "xhigh"]);
        // grok-4.5 stays curated with its 2026-07-14 metadata.
        let g45 = find(&entries, "grok-4.5");
        assert_eq!(g45.name, "Grok 4.5");
        assert_eq!(g45.max_context, Some(500_000));
        assert_eq!(g45.efforts, &["low", "medium", "high"]);
    }

    #[test]
    fn grok_family_alias_follows_the_pin() {
        // Default pin (the BASE slug): the base row owns the alias and its
        // `[1m]` twin is NOT preferred over it — deliberately unlike astra, so
        // that llmux advertises the conservative row as the family default
        // rather than the id Claude Code reads as an 800k budget against
        // xAI's real 500,000 ceiling.
        let pinned = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(find(&pinned, "grok-4.7").aliases, vec!["grok".to_string()]);
        assert!(
            find(&pinned, "grok-4.7[1m]").aliases.is_empty(),
            "pinning the base slug must not hand `grok` to the [1m] twin — that \
             would advertise the 1M-denominated id as the family default"
        );
        assert!(find(&pinned, "grok-4.6").aliases.is_empty());
        assert!(find(&pinned, "grok-4.5").aliases.is_empty());

        // Pinning the SUFFIXED id is a different, explicit request: the match
        // is on the full id, so the twin owns the alias and the base row does
        // not. Still a curated row, so nothing is synthesized.
        let pinned = catalog("grok-4.7[1m]", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(
            find(&pinned, "grok-4.7[1m]").aliases,
            vec!["grok".to_string()],
            "an operator who pins the suffixed id gets the alias there"
        );
        assert!(find(&pinned, "grok-4.7").aliases.is_empty());
        assert_eq!(pinned.len(), 72, "a curated pin synthesizes no row");

        // An older curated row can be pinned too — the alias moves to it.
        let pinned = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(find(&pinned, "grok-4.6").aliases, vec!["grok".to_string()]);
        assert!(find(&pinned, "grok-4.7[1m]").aliases.is_empty());
        assert!(find(&pinned, "grok-4.7").aliases.is_empty());
        assert!(find(&pinned, "grok-4.5").aliases.is_empty());

        // The older curated row can be pinned too — the alias moves to it.
        let pinned = catalog("grok-4.5", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(find(&pinned, "grok-4.5").aliases, vec!["grok".to_string()]);
        assert!(find(&pinned, "grok-4.7[1m]").aliases.is_empty());
        assert!(find(&pinned, "grok-4.7").aliases.is_empty());
        assert!(find(&pinned, "grok-4.6").aliases.is_empty());

        // Out-of-catalog pin: alias moves to the synthesized row, and NO
        // curated row keeps it.
        let pinned = catalog("grok-4.3", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert!(find(&pinned, "grok-4.7[1m]").aliases.is_empty());
        assert!(find(&pinned, "grok-4.7").aliases.is_empty());
        assert!(find(&pinned, "grok-4.6").aliases.is_empty());
        assert!(find(&pinned, "grok-4.5").aliases.is_empty());
        assert_eq!(find(&pinned, "grok-4.3").aliases, vec!["grok".to_string()]);

        // Exactly one owner in every case — the alias is never duplicated.
        for pin in [
            "grok-4.7",
            "grok-4.7[1m]",
            "grok-4.6",
            "grok-4.5",
            "grok-4.3",
        ] {
            let entries = catalog(pin, "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
            let owners = entries
                .iter()
                .filter(|e| e.aliases.iter().any(|a| a == "grok"))
                .count();
            assert_eq!(owners, 1, "pin {pin}");
        }
    }

    #[test]
    fn in_catalog_pin_does_not_synthesize_a_row() {
        // A curated pin: no synthesized row, alias on the row whose id IS the
        // pin — a base-slug pin never hands it to the `[1m]` twin (the
        // suffixed-pin case is in `grok_family_alias_follows_the_pin`),
        // count 72.
        for (pin, owner) in [
            ("grok-4.7", "grok-4.7"),
            ("grok-4.6", "grok-4.6"),
            ("grok-4.5", "grok-4.5"),
        ] {
            let entries = catalog(pin, "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
            assert_eq!(entries.len(), 72, "pin {pin}");
            let owners: Vec<&str> = entries
                .iter()
                .filter(|e| e.aliases.iter().any(|a| a == "grok"))
                .map(|e| e.id.as_ref())
                .collect();
            assert_eq!(owners, vec![owner], "pin {pin}");
        }
    }

    /// `gpt-5.5` left the catalog on 2026-11-19 (#309): the ChatGPT-account
    /// backend rejects it. Neither spelling is advertised any more.
    #[test]
    fn gpt_5_5_is_not_in_the_catalog() {
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for id in ["gpt-5.5", "gpt-5.5[1m]"] {
            assert!(
                entries.iter().all(|e| e.id != id),
                "{id} is not a catalog row"
            );
        }
    }

    #[test]
    fn out_of_catalog_pin_synthesizes_a_null_metadata_row() {
        // A pin outside the curated set (routable via provider passthrough)
        // gets exactly one synthesized owner of the "grok" alias.
        let entries = catalog("grok-code-fast-1", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(entries.len(), 73);
        let owners: Vec<&ModelEntry> = entries
            .iter()
            .filter(|e| e.aliases.iter().any(|a| a == "grok"))
            .collect();
        assert_eq!(owners.len(), 1, "exactly one owner of the grok alias");
        let synth = owners[0];
        assert_eq!(synth.id, "grok-code-fast-1");
        assert_eq!(synth.name, "grok-code-fast-1");
        assert_eq!(synth.max_context, None);
        assert_eq!(synth.efforts, &[] as &[&str], "unknown id → no efforts");
        assert_eq!(synth.group, "grok");
        // Appended after the curated grok rows — i.e. the LAST grok row (the
        // openrouter block follows the whole grok block, so this is no longer
        // the last entry of the catalog).
        let last_grok = entries
            .iter()
            .rfind(|e| e.group == "grok")
            .expect("at least one grok row");
        assert_eq!(last_grok.id, "grok-code-fast-1");
    }

    #[test]
    fn synthesized_pin_keeps_known_thinking_levels() {
        // A known reasoner pinned outside the curated set still gets its effort
        // menu from the thinking-level lookup, even though metadata is null.
        let entries = catalog("grok-4.3", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        assert_eq!(entries.len(), 73);
        // All four curated rows survive an out-of-catalog pin.
        assert_eq!(find(&entries, "grok-4.7[1m]").max_context, Some(500_000));
        assert_eq!(find(&entries, "grok-4.7").max_context, Some(500_000));
        assert_eq!(find(&entries, "grok-4.6").max_context, Some(500_000));
        assert_eq!(find(&entries, "grok-4.5").max_context, Some(500_000));
        let synth = find(&entries, "grok-4.3");
        assert_eq!(synth.efforts, &["none", "low", "medium", "high"]);
        assert_eq!(synth.max_context, None);
        assert_eq!(synth.aliases, vec!["grok".to_string()]);
    }

    #[test]
    fn gpt_5_6_sol_aliases_context_and_effort_count() {
        // `sol` moved to gpt-6.1-sol on 2026-10-06; the bare `gpt-5.6`
        // generation id stays here.
        let entries = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let sol = find(&entries, "gpt-5.6-sol");
        assert_eq!(sol.aliases, vec!["gpt-5.6".to_string()]);
        assert_eq!(sol.max_context, Some(272_000));
        assert_eq!(sol.efforts.len(), 6);
        assert!(find(&entries, "gpt-5.6-luna").aliases.is_empty());
    }

    #[test]
    fn gpt_6_1_sol_keeps_gpt_6_1_and_gen6_tiers_exist() {
        // openai/codex models.json @ d63a9b83 (2026-10-06): gpt-6.1-sol
        // (low..ultra), gpt-6-sol (low..ultra), gpt-6-luna (low..max). The
        // `[1m]` twins carry the published 1,050,000 (advertised as
        // 1_000_000, same as astra). Family aliases float: `sol` → 6.1-sol
        // from 2026-10-06 until it moved to 6.2-sol on 2026-11-18, `luna` →
        // 6-luna; `terra` → 6.1-terra since 2026-11-10 (generation 6 has no
        // terra). The bare `gpt-6.1` generation id stays on 6.1-sol, whose
        // base row carries models.json's context_window — 500000 since
        // commit 6c0cee502d21 (2026-11-17) raised it from 272000.
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let sol = find(&entries, "gpt-6.1-sol");
        assert_eq!(sol.aliases, vec!["gpt-6.1".to_string()]);
        assert_eq!(sol.max_context, Some(500_000));
        assert_eq!(sol.efforts.len(), 6);
        assert_eq!(sol.group, "codex");
        let twin = find(&entries, "gpt-6.1-sol[1m]");
        assert!(twin.aliases.is_empty());
        assert_eq!(twin.max_context, Some(1_000_000));
        assert_eq!(twin.efforts, sol.efforts);
        let six_sol = find(&entries, "gpt-6-sol");
        assert!(six_sol.aliases.is_empty());
        assert_eq!(six_sol.max_context, Some(272_000));
        assert_eq!(six_sol.efforts.len(), 6);
        assert_eq!(find(&entries, "gpt-6-sol[1m]").max_context, Some(1_000_000));
        let luna = find(&entries, "gpt-6-luna");
        assert_eq!(luna.aliases, vec!["luna".to_string()]);
        assert_eq!(luna.max_context, Some(272_000));
        assert_eq!(luna.efforts, &["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(
            find(&entries, "gpt-6-luna[1m]").max_context,
            Some(1_000_000)
        );
        assert_eq!(
            find(&entries, "gpt-6.1-terra").aliases,
            vec!["terra".to_string()]
        );
        for alias in ["sol", "terra", "luna", "gpt-6.1", "gpt-6.2", "gpt-6.3"] {
            let owners: Vec<&str> = entries
                .iter()
                .filter(|e| e.aliases.iter().any(|a| a == alias))
                .map(|e| e.id.as_ref())
                .collect();
            assert_eq!(
                owners.len(),
                1,
                "alias {alias:?} must have one owner, got {owners:?}"
            );
        }
    }

    #[test]
    fn gpt_6_1_terra_owns_the_terra_alias() {
        // openai/codex models.json @ caae161dd0c8 (entry added in commit
        // 126a0ee92ed2, released 2026-10-26): context_window 500000,
        // max_context_window 872000, low..ultra. The base row carries the
        // models.json 500000; the `[1m]` twin the published 1,050,000 as
        // 1_000_000. `terra` moved here from gpt-5.6-terra on 2026-11-10 and
        // stays here: generation 6.2 ships no terra tier.
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let terra = find(&entries, "gpt-6.1-terra");
        assert_eq!(terra.name, "GPT-6.1-Terra");
        assert_eq!(terra.aliases, vec!["terra".to_string()]);
        assert_eq!(terra.max_context, Some(500_000));
        assert_eq!(terra.efforts, CODEX_EFFORTS_FULL);
        assert_eq!(terra.group, "codex");
        let twin = find(&entries, "gpt-6.1-terra[1m]");
        assert_eq!(twin.name, "GPT-6.1-Terra [1M]");
        assert!(twin.aliases.is_empty(), "the [1m] twin is an opt-in");
        assert_eq!(twin.max_context, Some(1_000_000));
        assert_eq!(twin.efforts, CODEX_EFFORTS_FULL);
        // The 5.6 terra rows stay addressable by full id but own no alias.
        assert!(find(&entries, "gpt-5.6-terra").aliases.is_empty());
        assert!(find(&entries, "gpt-5.6-terra[1m]").aliases.is_empty());
        // Listed right after the gpt-6.1-sol pair, twin first.
        let codex_ids: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "codex")
            .map(|e| e.id.as_ref())
            .collect();
        assert_eq!(
            &codex_ids[6..10],
            &[
                "gpt-6.1-sol[1m]",
                "gpt-6.1-sol",
                "gpt-6.1-terra[1m]",
                "gpt-6.1-terra"
            ]
        );
        // 19 since the gpt-5.5 row left (2026-11-19, #309); 21 since the
        // gpt-6.3-astra pair landed (2026-12-13).
        assert_eq!(codex_ids.len(), 21);
        // Every codex alias has exactly one owner.
        let mut aliases: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "codex")
            .flat_map(|e| e.aliases.iter().map(String::as_str))
            .collect();
        aliases.sort_unstable();
        for pair in aliases.windows(2) {
            assert_ne!(pair[0], pair[1], "duplicate codex alias {:?}", pair[0]);
        }
    }

    #[test]
    fn gpt_6_2_sol_and_astra_own_sol_and_astra() {
        // openai/codex models.json @ 6c0cee502d21 ("Add GPT-6.2 Sol and
        // Astra", 2026-11-17; fetched 2026-11-18): both low..ultra, sol
        // context_window 500000, astra 272000 (max_context_window 872000 on
        // both). Base rows carry those figures, the `[1m]` twins OpenAI's
        // published 1,050,000 as 1_000_000. `sol` moved here from
        // gpt-6.1-sol and `astra` from gpt-6-astra[1m]; the new bare
        // `gpt-6.2` generation id names the flagship, sol. `astra` moved on
        // to gpt-6.3-astra[1m] on 2026-12-13; sol stays (6.3 has no sol).
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for (id, name, ctx, aliases) in [
            (
                "gpt-6.2-sol",
                "GPT-6.2-Sol",
                500_000,
                vec!["sol", "gpt-6.2"],
            ),
            ("gpt-6.2-sol[1m]", "GPT-6.2-Sol [1M]", 1_000_000, vec![]),
            ("gpt-6.2-astra", "GPT-6.2-Astra", 272_000, vec![]),
            ("gpt-6.2-astra[1m]", "GPT-6.2-Astra [1M]", 1_000_000, vec![]),
        ] {
            let e = find(&entries, id);
            assert_eq!(e.name, name, "{id}");
            assert_eq!(e.max_context, Some(ctx), "{id}");
            assert_eq!(e.efforts, CODEX_EFFORTS_FULL, "{id}");
            assert_eq!(e.group, "codex", "{id}");
            assert_eq!(e.aliases, aliases, "{id}");
        }
        // Generation 6.2 follows the 6.3 pair, sol pair then astra pair,
        // twin first in each.
        let codex_ids: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "codex")
            .map(|e| e.id.as_ref())
            .collect();
        assert_eq!(
            &codex_ids[2..6],
            &[
                "gpt-6.2-sol[1m]",
                "gpt-6.2-sol",
                "gpt-6.2-astra[1m]",
                "gpt-6.2-astra"
            ]
        );
        // Each moved or new alias has exactly one owner; the ones that did
        // not move stay put (6.2 has no terra / luna tier, and the bare
        // generation ids keep naming their own generation's flagship).
        for (alias, owner) in [
            ("sol", "gpt-6.2-sol"),
            ("astra", "gpt-6.3-astra[1m]"),
            ("gpt-6.2", "gpt-6.2-sol"),
            ("gpt-6.1", "gpt-6.1-sol"),
            ("gpt-6", "gpt-6-astra[1m]"),
            ("terra", "gpt-6.1-terra"),
            ("luna", "gpt-6-luna"),
        ] {
            let owners: Vec<&str> = entries
                .iter()
                .filter(|e| e.aliases.iter().any(|a| a == alias))
                .map(|e| e.id.as_ref())
                .collect();
            assert_eq!(owners, vec![owner], "alias {alias:?}");
        }
    }

    #[test]
    fn only_gpt_6_3_astra_takes_audio() {
        let entries = catalog("grok-4.7", "", "");
        for entry in &entries {
            let audio = entry.input_modalities.contains(&"audio");
            let base = entry.id.strip_suffix("[1m]").unwrap_or(&entry.id);
            assert_eq!(audio, base == "gpt-6.3-astra", "{}", entry.id);
            assert_eq!(
                entry.input_modalities.first(),
                Some(&"text"),
                "{}",
                entry.id
            );
        }
        assert!(takes_audio("GPT-6.3-Astra[1m]"));
        assert!(!takes_audio("gpt-6.2-astra"));
        assert!(!takes_audio("astra"), "aliases resolve before the check");
        // An out-of-catalog OpenRouter pin claims nothing past text.
        let stale = catalog("grok-4.7", "", "stealth/ox-alpha");
        assert_eq!(
            find(&stale, "or-stealth/ox-alpha").input_modalities,
            ["text"]
        );
    }

    #[test]
    fn gpt_6_3_astra_owns_astra_and_its_generation_id() {
        // openai/codex models.json @ 219674a ("Add GPT-6.3 Astra to the Codex
        // model catalogs", 2026-12-11; fetched 2026-12-13): context_window
        // 272000 (max_context_window 872000), low..ultra (+ `persistent`,
        // not modelled, #349), priority 1. The base row carries 272000, the
        // `[1m]` twin OpenAI's published 1,050,000 as 1_000_000. Generation
        // 6.3 ships only Astra, so `astra` moved here from gpt-6.2-astra[1m]
        // and the bare `gpt-6.3` sits beside it on the twin — the astra
        // arrangement `gpt-6` follows on gpt-6-astra[1m].
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for (id, name, ctx, aliases) in [
            (
                "gpt-6.3-astra[1m]",
                "GPT-6.3-Astra [1M]",
                1_000_000,
                vec!["astra", "gpt-6.3"],
            ),
            ("gpt-6.3-astra", "GPT-6.3-Astra", 272_000, vec![]),
        ] {
            let e = find(&entries, id);
            assert_eq!(e.name, name, "{id}");
            assert_eq!(e.max_context, Some(ctx), "{id}");
            // The full menu plus `persistent` (#349), last.
            assert_eq!(e.efforts, CODEX_EFFORTS_PERSISTENT, "{id}");
            assert_eq!(e.efforts.last().copied(), Some("persistent"), "{id}");
            assert_eq!(e.group, "codex", "{id}");
            assert_eq!(e.aliases, aliases, "{id}");
        }
        // The newest generation (models.json priority 1) leads the codex
        // block, twin first.
        let codex_ids: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "codex")
            .map(|e| e.id.as_ref())
            .collect();
        assert_eq!(&codex_ids[..2], &["gpt-6.3-astra[1m]", "gpt-6.3-astra"]);
        // No 6.3 tier other than astra is invented.
        for absent in ["gpt-6.3-sol", "gpt-6.3-terra", "gpt-6.3-luna", "gpt-6.3"] {
            assert!(entries.iter().all(|e| e.id != absent), "{absent}");
        }
    }

    #[test]
    fn gpt_6_astra_aliases_context_and_effort_count() {
        // Astra alias ownership contract (fix-astra-alias-1m): unlike the
        // sol/terra/luna pattern where the base row owns the bare variant
        // alias, the astra bare aliases belong to a `[1m]` twin — so they
        // RESOLVE to that row's upstream slug and to the 1M figure this
        // catalog advertises for it. That is catalog resolution only: Claude
        // Code still gives a BARE `astra` its 200k assumption (it sizes off
        // the submitted id), so the client-side 1M denominator needs
        // `astra[1m]` or the `[1M]` picker row. `astra` moved to
        // gpt-6.2-astra[1m] on 2026-11-18 and to gpt-6.3-astra[1m] on
        // 2026-12-13; the bare generation ids `gpt-6` / `gpt-6.3` sit on
        // their own generation's twin. The base rows keep their openai/codex
        // catalog window (272_000) and advertise NO aliases; six efforts on
        // every row.
        let entries = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for base in ["gpt-6-astra", "gpt-6.2-astra", "gpt-6.3-astra"] {
            let astra = find(&entries, base);
            assert!(
                astra.aliases.is_empty(),
                "base {base} must carry no aliases (they belong to the [1m] twin), \
                 got {:?}",
                astra.aliases
            );
            assert_eq!(astra.max_context, Some(272_000), "{base}");
            // Six efforts; generation 6.3 adds `persistent` (#349).
            let efforts = if base == "gpt-6.3-astra" { 7 } else { 6 };
            assert_eq!(astra.efforts.len(), efforts, "{base}");
            assert_eq!(astra.group, "codex", "{base}");
        }
        assert_eq!(find(&entries, "gpt-6-astra").name, "GPT-6-Astra");
        // The `[1m]` twins own the bare aliases and advertise OpenAI's
        // published 1M window.
        let twin = find(&entries, "gpt-6-astra[1m]");
        assert_eq!(twin.name, "GPT-6-Astra [1M]");
        assert_eq!(twin.max_context, Some(1_000_000));
        assert_eq!(twin.efforts, find(&entries, "gpt-6-astra").efforts);
        assert_eq!(
            twin.aliases,
            vec!["gpt-6".to_string()],
            "gpt-6-astra[1m] keeps only the gpt-6 generation alias"
        );
        assert_eq!(
            find(&entries, "gpt-6.3-astra[1m]").aliases,
            vec!["astra".to_string(), "gpt-6.3".to_string()],
            "gpt-6.3-astra[1m] owns the astra alias and its generation id"
        );
        assert!(
            find(&entries, "gpt-6.2-astra[1m]").aliases.is_empty(),
            "gpt-6.2-astra[1m] gave astra up on 2026-12-13"
        );
        // Catalog-wide uniqueness: without this scan, the base-row emptiness
        // above would still pass if some unrelated row silently grabbed the
        // same alias. sol, terra, luna and the other generation ids stay put
        // after the 2026-12-13 move (6.3 has no sol / terra / luna tier).
        for (alias, owner) in [
            ("astra", "gpt-6.3-astra[1m]"),
            ("gpt-6.3", "gpt-6.3-astra[1m]"),
            ("gpt-6", "gpt-6-astra[1m]"),
            ("sol", "gpt-6.2-sol"),
            ("gpt-6.2", "gpt-6.2-sol"),
            ("terra", "gpt-6.1-terra"),
            ("luna", "gpt-6-luna"),
        ] {
            let owners: Vec<&str> = entries
                .iter()
                .filter(|e| e.aliases.iter().any(|a| a == alias))
                .map(|e| e.id.as_ref())
                .collect();
            assert_eq!(
                owners,
                vec![owner],
                "alias {alias:?} must be owned solely by {owner}, got {owners:?}"
            );
        }
    }

    #[test]
    fn codex_1m_rows_advertise_the_probed_window_without_aliases() {
        // The `[1m]` opt-in advertises the same 1_000_000 the claude `[1m]`
        // rows do, on OpenAI's published 1,050,000 family window; the
        // 2026-08-21 probes corroborate it (sol: 910,229 accepted / ~936k
        // rejected; terra: 555,029 accepted, no ceiling found). The base rows
        // keep the openai/codex catalog's 272,000 (re-read 2026-10-08) (the non-opt-in
        // denominator).
        let entries = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for (id, name) in [
            ("gpt-5.6-sol[1m]", "GPT-5.6-Sol [1M]"),
            ("gpt-5.6-terra[1m]", "GPT-5.6-Terra [1M]"),
        ] {
            let e = find(&entries, id);
            assert_eq!(e.name, name);
            assert_eq!(e.max_context, Some(1_000_000), "{id}");
            assert_eq!(e.group, "codex", "{id}");
            assert_eq!(e.efforts, CODEX_EFFORTS_FULL, "{id}");
            // Aliases stay on the base row — a suffix is an explicit opt-in.
            assert!(e.aliases.is_empty(), "{id} carries no alias");
        }
        assert_eq!(find(&entries, "gpt-5.6-sol").max_context, Some(272_000));
        assert_eq!(find(&entries, "gpt-5.6-terra").max_context, Some(272_000));
        assert_eq!(find(&entries, "gpt-5.6-luna").max_context, Some(272_000));
        // Not curated: luna still 404s upstream, gpt-5.5 is a 272k family.
        for absent in ["gpt-5.6-luna[1m]", "gpt-5.5[1m]"] {
            assert!(
                !entries.iter().any(|e| e.id == absent),
                "{absent} must not be curated"
            );
        }
    }

    #[test]
    fn dropped_ids_are_absent() {
        let entries = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for gone in [
            "gpt-5.5-codex",
            "gpt-5-codex",
            "grok-4.3",
            "grok-3-mini",
            "grok-build-0.1",
            "grok-composer-2.5-fast",
        ] {
            assert!(
                !entries.iter().any(|e| e.id == gone),
                "{gone} must not be curated"
            );
        }
    }

    #[test]
    fn openrouter_dead_rows_are_retired_and_or_lands_on_nemotron_ultra() {
        // #243: 0 endpoints on 2026-11-10, absent from `GET /api/v1/models`
        // on 2026-11-18 — retired from the curated set and its resolver.
        // `or-dots-3-note` and `or-north-mini-code` followed on 2026-12-13
        // (not listed, 0 endpoints; dots was gone before its 2026-12-31
        // expiration date).
        let entries = catalog("grok-4.7", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        for (gone, slug) in [
            ("or-ox-alpha", "stealth/ox-alpha"),
            ("or-glm-5.2", "z-ai/glm-5.2:free"),
            ("or-laguna-s-2.1", "poolside/laguna-s-2.1:free"),
            ("or-gpt-oss-20b", "openai/gpt-oss-20b:free"),
            ("or-dots-3-note", "dots-studio/dots-3-note-preview:free"),
            ("or-north-mini-code", "cohere/north-mini-code:free"),
        ] {
            assert!(
                !entries.iter().any(|e| e.id == gone),
                "{gone} must not be curated"
            );
            assert_eq!(resolve_openrouter_alias(gone), None, "{gone}");
            assert!(
                OPENROUTER_MODELS.iter().all(|&(_, s, ..)| s != slug),
                "{slug} must not be curated"
            );
            // A persisted pin naming it, in either spelling, is healed at
            // config load, and its recorded usage keeps the $0 price.
            assert!(is_retired_openrouter_pin(gone), "{gone}");
            assert!(is_retired_openrouter_pin(slug), "{slug}");
            assert!(RETIRED_OPENROUTER_SLUGS.contains(&slug), "{slug}");
        }
        // The two lists stay index-aligned (id i retires slug i).
        assert_eq!(RETIRED_OPENROUTER_IDS.len(), RETIRED_OPENROUTER_SLUGS.len());
        // Live rows are not retired.
        for (_, live, ..) in OPENROUTER_MODELS {
            assert!(!is_retired_openrouter_pin(live), "{live}");
        }
        let or_ids: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "openrouter")
            .map(|e| e.id.as_ref())
            .collect();
        assert_eq!(
            or_ids,
            vec![
                "or-free",
                "or-nemotron-3-ultra",
                "or-nemotron-3.5-lightning",
                "or-gemma-4-31b",
            ]
        );
        // The default pin is the curated Nemotron 3 Ultra slug, so a bare
        // `or` lands on that row and nothing is synthesized.
        assert_eq!(
            OPENROUTER_DEFAULT_PIN,
            "nvidia/nemotron-3-ultra-550b-a55b:free"
        );
        let owners: Vec<&str> = entries
            .iter()
            .filter(|e| e.aliases.iter().any(|a| a == "or"))
            .map(|e| e.id.as_ref())
            .collect();
        assert_eq!(owners, vec!["or-nemotron-3-ultra"]);
        assert_eq!(
            resolve_openrouter_alias("or-nemotron-3-ultra"),
            Some(OPENROUTER_DEFAULT_PIN)
        );
        // A loaded config can no longer carry a retired slug (`config::load_path`
        // moves it to the new default), but a pin that reaches `catalog()` any
        // other way is treated like any other uncurated pin: the alias goes to
        // a synthesized null-metadata row.
        let stale = catalog("grok-4.7", "gpt-5.6-sol", "stealth/ox-alpha");
        assert_eq!(stale.len(), entries.len() + 1);
        let synth = find(&stale, "or-stealth/ox-alpha");
        assert_eq!(synth.aliases, vec!["or".to_string()]);
        assert_eq!(synth.max_context, None);
        assert!(find(&stale, "or-nemotron-3-ultra").aliases.is_empty());
    }

    #[test]
    fn entry_serializes_with_all_required_fields() {
        let entries = catalog("grok-4.5", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let value = serde_json::to_value(find(&entries, "grok-4.5")).unwrap();
        let obj = value.as_object().unwrap();
        // Required keys present (additive evolution may add more).
        for key in [
            "id",
            "aliases",
            "name",
            "efforts",
            "max_context",
            "group",
            "input_modalities",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }

        // The serialized string preserves struct field order for the required
        // fields (pinned so the wire contract stays stable).
        let json = serde_json::to_string(find(&entries, "grok-4.5")).unwrap();
        assert_eq!(
            json,
            r#"{"id":"grok-4.5","aliases":["grok"],"name":"Grok 4.5","efforts":["low","medium","high"],"max_context":500000,"group":"grok","input_modalities":["text","image"]}"#
        );

        // Same contract for the newer curated row, pinned so it owns the alias.
        let entries = catalog("grok-4.6", "gpt-5.6-sol", OPENROUTER_DEFAULT_PIN);
        let json = serde_json::to_string(find(&entries, "grok-4.6")).unwrap();
        assert_eq!(
            json,
            r#"{"id":"grok-4.6","aliases":["grok"],"name":"Grok 4.6","efforts":["low","medium","high","xhigh"],"max_context":500000,"group":"grok","input_modalities":["text","image"]}"#
        );
    }
}
