//! Model-aware backend-group routing (PURE).
//!
//! An inbound Anthropic Messages request names a `model`; this module maps
//! that name to a [`BackendGroup`] — the pool of accounts that can serve it.
//! Five groups exist: [`BackendGroup::Claude`] (oauth + apikey accounts,
//! served by the Anthropic provider), [`BackendGroup::Codex`] (chatgpt
//! oauth accounts, served by the codex provider), [`BackendGroup::Grok`]
//! (xAI grok oauth accounts, served by the grok provider),
//! [`BackendGroup::OpenRouter`] (OpenRouter API-key accounts, served by the
//! openrouter provider — a passthrough, NOT a translator, because OpenRouter
//! exposes a native Anthropic Messages endpoint; docs/openrouter/spec.md), and
//! [`BackendGroup::Gemini`] (Google Antigravity oauth accounts, served by the
//! gemini provider — a translator, Messages ↔ Cloud Code `v1internal`;
//! docs/gemini/spec.md).
//! The scheduler then picks the best eligible account *within* that group,
//! sticky per group.
//!
//! Everything here is a deterministic function of its inputs — no IO, no
//! clock, no shared state — so it is unit-test heavy by design. The
//! classifier is built once from config (or the builtin defaults) and shared
//! read-only behind an `Arc`.

/// Which backend pool an account belongs to / a model routes to.
///
/// `Ord` is derived so the group can key a `BTreeMap` (per-group stickiness)
/// with a stable, total order: `Claude < Codex < Grok < OpenRouter < Gemini`.
/// That order also makes `Claude` the representative group when a scalar must
/// be chosen (status output picks the claude slot first) and fixes the
/// `on_empty_group` fallback scan order (docs/grok/spec.md §R5). OpenRouter
/// and then Gemini were each appended LAST precisely so neither of those
/// established behaviors moves (docs/gemini/spec.md §R1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BackendGroup {
    Claude,
    Codex,
    Grok,
    OpenRouter,
    Gemini,
}

impl BackendGroup {
    /// Group an account belongs to, derived from its credential `kind`
    /// (`"oauth" | "apikey" | "codex" | "grok" | "openrouter" | "gemini"` —
    /// see [`crate::config::AccountCredential::kind`]). Codex credentials are
    /// the Codex group, grok credentials the Grok group, openrouter
    /// credentials the OpenRouter group, gemini credentials the Gemini group;
    /// everything else is Claude.
    pub fn from_kind(kind: &str) -> Self {
        match kind {
            "codex" => Self::Codex,
            "grok" => Self::Grok,
            "openrouter" => Self::OpenRouter,
            "gemini" => Self::Gemini,
            _ => Self::Claude,
        }
    }

    /// Every group, in the canonical `Ord` order
    /// (`Claude < Codex < Grok < OpenRouter < Gemini`). Single source for
    /// "scan all groups" loops (fallback resolution, status rendering).
    pub const ALL: &'static [BackendGroup] = &[
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::OpenRouter,
        Self::Gemini,
    ];

    /// Lowercase label for logs / status output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::OpenRouter => "openrouter",
            Self::Gemini => "gemini",
        }
    }

    /// Inverse of [`Self::as_str`]: parse a group label back into the enum.
    /// Unknown labels degrade to [`Self::Claude`] (the representative group),
    /// so a newer server's group never strands the display.
    pub fn from_label(label: &str) -> Self {
        match label {
            "codex" => Self::Codex,
            "grok" => Self::Grok,
            "openrouter" => Self::OpenRouter,
            "gemini" => Self::Gemini,
            _ => Self::Claude,
        }
    }

    /// Whether this group's provider must TRANSLATE the Anthropic Messages
    /// body into a foreign wire format (and its stream back) — codex and grok
    /// (Messages↔Responses + an SSE converter) and gemini (Messages ↔ the
    /// Cloud Code `v1internal` envelope + its SSE). Claude is the native upstream;
    /// OpenRouter serves the Anthropic Messages format natively too
    /// (docs/openrouter/spec.md), so both are byte-level passthroughs.
    ///
    /// Exhaustive on purpose: a new group is a COMPILE ERROR here rather
    /// than a silent default. Getting this wrong is body corruption, not
    /// degradation — a native-Messages backend wrongly marked as translating
    /// would have its payload run through the Responses converter.
    pub fn needs_body_translation(self) -> bool {
        match self {
            Self::Codex | Self::Grok | Self::Gemini => true,
            Self::Claude | Self::OpenRouter => false,
        }
    }

    /// Whether this group's upstream implements ONLY `POST /v1/messages` —
    /// i.e. it has no `/v1/messages/count_tokens` sibling and no other
    /// Anthropic endpoint. True for every non-Anthropic group.
    ///
    /// This is a DIFFERENT question from [`Self::needs_body_translation`], and
    /// conflating them has already cost one defect: `count_tokens`'s local
    /// estimate used to hang off the translate flag, so when OpenRouter joined
    /// as a non-translating group its `count_tokens` calls were proxied to an
    /// endpoint that live-probes 404 (2026-08-21) — on a path Claude Code hits
    /// for every context measurement. Two questions, two predicates, both
    /// exhaustive.
    pub fn serves_messages_only(self) -> bool {
        match self {
            Self::Codex | Self::Grok | Self::OpenRouter | Self::Gemini => true,
            Self::Claude => false,
        }
    }
}

impl std::fmt::Display for BackendGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One model-matching rule. A model string (already lowercased) matches when
/// it satisfies the `kind`; the first matching rule (config order, then
/// builtins) decides the group.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rule {
    /// Matches when the model starts with this (lowercase) prefix.
    Prefix(String),
    /// Matches when the model contains this (lowercase) substring.
    Substring(String),
    /// Matches the model exactly (lowercase).
    Exact(String),
}

impl Rule {
    fn matches(&self, model_lower: &str) -> bool {
        match self {
            Rule::Prefix(p) => model_lower.starts_with(p.as_str()),
            Rule::Substring(s) => model_lower.contains(s.as_str()),
            Rule::Exact(e) => model_lower == e.as_str(),
        }
    }

    /// Parse a config rule token. `"codex"`-style bare words are substrings;
    /// `*`/wildcards are not supported — a token is treated as a PREFIX rule
    /// unless it is wrapped: `~substr` → substring, `=exact` → exact. This
    /// keeps the common config case (`"claude-"`, `"gpt-"`) a simple prefix
    /// while still allowing the two builtin special cases to be expressed.
    fn parse(token: &str) -> Self {
        let token = token.trim().to_ascii_lowercase();
        if let Some(rest) = token.strip_prefix('~') {
            Rule::Substring(rest.to_string())
        } else if let Some(rest) = token.strip_prefix('=') {
            Rule::Exact(rest.to_string())
        } else {
            Rule::Prefix(token)
        }
    }
}

/// Builtin codex rules: `gpt-` / `o1`-`o4` prefixes, `codex` substring, the
/// exact `gpt-5.5` / `gpt-5.6` / `gpt-6` family ids (all already covered by the
/// `gpt-` prefix, but kept explicit so the intent survives a future prefix
/// change — the same rationale as the pre-existing `gpt-5.5` / `gpt-5.6`
/// rules), and the bare variant aliases `sol` / `terra` / `luna` / `astra`,
/// which carry NO `gpt-` prefix and therefore NEED their exact rules. The
/// codex provider resolves each alias to a concrete slug, the latest gpt
/// generation of that variant (`sol` → `gpt-6.2-sol` since 2026-11-18,
/// `astra` → `gpt-6.3-astra` since 2026-12-13) — see
/// [`crate::provider::codex`]. `gpt-6.3*` needs no rule of its own: the
/// `gpt-` prefix routes it.
fn builtin_codex_rules() -> Vec<Rule> {
    vec![
        Rule::Prefix("gpt-".to_string()),
        Rule::Prefix("o1".to_string()),
        Rule::Prefix("o3".to_string()),
        Rule::Prefix("o4".to_string()),
        Rule::Substring("codex".to_string()),
        Rule::Exact("gpt-5.5".to_string()),
        Rule::Exact("gpt-5.6".to_string()),
        Rule::Exact("gpt-5.6-sol".to_string()),
        Rule::Exact("gpt-6".to_string()),
        Rule::Exact("gpt-6-astra".to_string()),
        Rule::Exact("sol".to_string()),
        Rule::Exact("terra".to_string()),
        Rule::Exact("luna".to_string()),
        Rule::Exact("astra".to_string()),
    ]
}

/// Builtin claude rules: the Anthropic model families plus the fable alias.
fn builtin_claude_rules() -> Vec<Rule> {
    vec![
        Rule::Prefix("claude".to_string()),
        Rule::Prefix("opus".to_string()),
        Rule::Prefix("sonnet".to_string()),
        Rule::Prefix("haiku".to_string()),
        Rule::Prefix("fable".to_string()),
    ]
}

/// Builtin grok rules: the xAI model family (`grok-4.5`, `grok-build-0.1`, …).
fn builtin_grok_rules() -> Vec<Rule> {
    vec![Rule::Prefix("grok".to_string())]
}

/// Builtin openrouter rules (docs/openrouter/spec.md §R2): the user-facing
/// `or-` model prefix (`or-nemotron-3-ultra`, `or-gemma-4-31b`,
/// `or-google/gemma-4-26b-a4b-it:free`),
/// the bare `or` family alias (resolves to the live free-model pin, mirroring
/// bare `grok`), and the raw `openrouter/` vendor prefix so OpenRouter's own
/// router slugs (`openrouter/free`) route here when named verbatim.
///
/// Disjointness from the other builtin families is checked in the unit tests
/// below: codex owns `gpt-`/`o1`/`o3`/`o4`/`~codex`, claude owns
/// `claude|opus|sonnet|haiku|fable`, grok owns `grok` — none of which is a
/// prefix of `or-` or of the bare `or`.
fn builtin_openrouter_rules() -> Vec<Rule> {
    vec![
        Rule::Prefix("or-".to_string()),
        Rule::Exact("or".to_string()),
        Rule::Prefix("openrouter/".to_string()),
    ]
}

/// Builtin gemini rules (docs/gemini/spec.md §R1): the `gemini` prefix covers
/// the bare family alias (`gemini`) and every Antigravity id
/// (`gemini-3.8-flash-high`, `gemini-4-argon`, `gemini-4-neon-xhigh`, …); the
/// Gemini 4 element aliases `argon`, `neon`, `carbon`, `hydrogen` and
/// `helium` (`crate::catalog::GEMINI_MODELS`; `neon` / `carbon` /
/// `hydrogen` since 2026-11-21, `helium` since 2026-12-22) carry no
/// `gemini` prefix and therefore NEED their exact rules (same reason as
/// codex's bare `sol` / `astra`). `gemini-helium-*` needs none: the prefix
/// covers it.
///
/// Disjoint from the other builtin families (pinned in the unit tests below):
/// no codex/claude/grok/openrouter rule matches `gemini…` or an element
/// alias, and no gemini rule matches any of their ids. OpenRouter's own
/// `or-google/gemini-…` slugs stay OpenRouter's — the `or-` anchor is checked
/// first in [`Classifier::classify`].
fn builtin_gemini_rules() -> Vec<Rule> {
    vec![
        Rule::Prefix("gemini".to_string()),
        Rule::Exact("argon".to_string()),
        Rule::Exact("neon".to_string()),
        Rule::Exact("carbon".to_string()),
        Rule::Exact("hydrogen".to_string()),
        Rule::Exact("helium".to_string()),
    ]
}

/// Compiled model→group classifier. First-match-wins over the openrouter,
/// codex, claude, grok and gemini rules (in that order, see
/// [`Self::classify`]); an unmatched (or absent) model falls back to
/// `default_group`. Built from config overrides when present, else builtins.
#[derive(Debug, Clone)]
pub struct Classifier {
    codex_rules: Vec<Rule>,
    claude_rules: Vec<Rule>,
    grok_rules: Vec<Rule>,
    openrouter_rules: Vec<Rule>,
    gemini_rules: Vec<Rule>,
    default_group: BackendGroup,
}

impl Default for Classifier {
    /// Builtin defaults: codex = `gpt-`/`o1`/`o3`/`o4` prefixes + `codex`
    /// substring + exact `gpt-5.5`; claude = the Anthropic families; fallback
    /// = Claude.
    fn default() -> Self {
        Self {
            codex_rules: builtin_codex_rules(),
            claude_rules: builtin_claude_rules(),
            grok_rules: builtin_grok_rules(),
            openrouter_rules: builtin_openrouter_rules(),
            gemini_rules: builtin_gemini_rules(),
            default_group: BackendGroup::Claude,
        }
    }
}

impl Classifier {
    /// Build from config-supplied model lists. An EMPTY list for a group
    /// keeps that group's builtin rules (so partial config doesn't silently
    /// drop a whole family); a non-empty list REPLACES the builtins for that
    /// group (config override beats builtin). `default_group` is parsed from
    /// the config string (`"codex"` → Codex, anything else → Claude).
    pub fn from_config(
        claude_models: &[String],
        codex_models: &[String],
        grok_models: &[String],
        openrouter_models: &[String],
        gemini_models: &[String],
        default_group: &str,
    ) -> Self {
        let claude_rules = if claude_models.is_empty() {
            builtin_claude_rules()
        } else {
            claude_models.iter().map(|m| Rule::parse(m)).collect()
        };
        let codex_rules = if codex_models.is_empty() {
            builtin_codex_rules()
        } else {
            codex_models.iter().map(|m| Rule::parse(m)).collect()
        };
        let grok_rules = if grok_models.is_empty() {
            builtin_grok_rules()
        } else {
            grok_models.iter().map(|m| Rule::parse(m)).collect()
        };
        let openrouter_rules = if openrouter_models.is_empty() {
            builtin_openrouter_rules()
        } else {
            openrouter_models.iter().map(|m| Rule::parse(m)).collect()
        };
        let gemini_rules = if gemini_models.is_empty() {
            builtin_gemini_rules()
        } else {
            gemini_models.iter().map(|m| Rule::parse(m)).collect()
        };
        Self {
            codex_rules,
            claude_rules,
            grok_rules,
            openrouter_rules,
            gemini_rules,
            // One label→group parser for the whole crate
            // ([`BackendGroup::from_label`]): a second hand-rolled map here
            // means every new group must be added twice, and missing THIS one
            // degrades a valid `routing.default_group` to Claude silently
            // while status/API parsing still recognizes it.
            default_group: BackendGroup::from_label(
                default_group.trim().to_ascii_lowercase().as_str(),
            ),
        }
    }

    /// Classify a model name to a group. The name is TRIMMED and
    /// ASCII-lowercased before rule matching, so the rules see exactly the
    /// string the alias resolvers see — `catalog::resolve_claude_alias` and
    /// the Anthropic provider's `resolve_client_alias` both trim+lowercase,
    /// and the alias contract is advertised as whitespace-tolerant. Without
    /// the trim, `"  opus"` defeats `Rule::Prefix("opus")` (`starts_with`) and
    /// only lands on claude by luck of `default_group` — under a non-claude
    /// default it would route to the wrong backend. Leading/trailing
    /// whitespace is never meaningful in a model slug for any group.
    ///
    /// One trailing `[1m]` context-window suffix is also stripped: it is
    /// client-side display metadata (Claude Code derives its context readout
    /// from the model string), so `sol[1m]` must classify exactly like `sol`.
    /// Prefix rules such as `gpt-` survive the suffix on their own, but EXACT
    /// rules — the bare variant aliases — do not, and would land on
    /// `default_group` (the wrong backend).
    ///
    /// `None` (no model in the body) routes to the configured default group.
    /// OpenRouter rules are checked first (see the comment below), then codex,
    /// claude, grok and gemini; an unrecognized model falls back to
    /// `default_group`. (Apart from the openrouter/codex pair the rule
    /// families are disjoint by construction — `gpt-`/`o*` vs Anthropic names
    /// vs `grok` vs `gemini` and its element aliases — so the check order only decides ties a
    /// user creates with overlapping config overrides. Gemini is checked LAST,
    /// appended like its group's `Ord` position, so no existing override's
    /// tie-break moves.)
    pub fn classify(&self, model: Option<&str>) -> BackendGroup {
        let Some(model) = model else {
            return self.default_group;
        };
        let lower = model.trim().to_ascii_lowercase();
        let lower = lower
            .strip_suffix("[1m]")
            .map(str::to_string)
            .unwrap_or(lower);
        // OpenRouter FIRST. Its builtin selectors are explicit and anchored
        // (`or-` / `openrouter/` prefixes, exact `or`), while codex owns the
        // greedy `Substring("codex")` — so a perfectly valid escape-hatch slug
        // like `or-openai/gpt-5-codex` would otherwise be stolen by codex and
        // sent to the ChatGPT backend, which has never heard of it. Most
        // specific selector wins; this is the only pair where the builtin
        // families are not disjoint.
        if self.openrouter_rules.iter().any(|r| r.matches(&lower)) {
            return BackendGroup::OpenRouter;
        }
        if self.codex_rules.iter().any(|r| r.matches(&lower)) {
            return BackendGroup::Codex;
        }
        if self.claude_rules.iter().any(|r| r.matches(&lower)) {
            return BackendGroup::Claude;
        }
        if self.grok_rules.iter().any(|r| r.matches(&lower)) {
            return BackendGroup::Grok;
        }
        if self.gemini_rules.iter().any(|r| r.matches(&lower)) {
            return BackendGroup::Gemini;
        }
        self.default_group
    }
}

/// Extract the `model` field from an Anthropic Messages JSON body, if any.
/// A non-JSON body, or one with no string `model`, yields `None` — the
/// classifier then routes by the default group. This is the single source of
/// the model-extraction logic the Anthropic provider's `request_out` reuses.
pub fn model_from_body(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("model")?
        .as_str()
        .map(str::to_string)
}

/// The scope label the Anthropic usage poll uses for the per-model weekly
/// bucket that governs Fable requests (`limits[].scope.model.display_name`,
/// verbatim "Fable" — `.prd/13-usage-raw-sources.md` §Carrier 1). Single source
/// of the label that keys Fable-scoped cooldowns and the `fable_weekly`
/// accessor; matched case-insensitively everywhere it is used.
pub const FABLE_SCOPE_LABEL: &str = "Fable";

/// Model families that route to the Fable weekly bucket. CENTRAL registry —
/// the ONLY place a model string is decided to be Fable-scoped, so the
/// scheduler never grows ad-hoc `contains("fable")` checks. Extend here when a
/// new Fable-family id appears.
const FABLE_FAMILIES: &[&str] = &["fable"];

/// Whether a requested model is Fable-family (case-insensitive). `None` (no
/// model in the body) is NOT Fable — such a request routes by the default group
/// and must never be treated as Fable-scoped. The scheduler uses this to decide
/// whether a request is additionally gated by an account's Fable-scoped
/// cooldown / preemptive Fable-critical exclusion; non-Fable requests ignore
/// that state entirely.
///
/// Uses `contains` (not `starts_with`) deliberately: the only observed id is
/// `fable-5` but a vendor-prefixed variant (`claude-fable-…`) must still be
/// caught, and "fable" is distinctive enough that a false positive is
/// negligible. Being conservative here would wrongly park a Fable-exhausted
/// account's whole capacity — the exact bug W2 fixes — so the classifier errs
/// toward recognizing Fable.
pub fn is_fable_model(model: Option<&str>) -> bool {
    let Some(model) = model else {
        return false;
    };
    let lower = model.to_ascii_lowercase();
    FABLE_FAMILIES.iter().any(|fam| lower.contains(fam))
}

/// Extract `metadata.user_id` from an Anthropic Messages JSON body, if any.
/// This is the keyless per-client attribution identity for proxy metering
/// (issue #32): present in ~98.9% of real requests and stable per session,
/// account-independent. A non-JSON body, a missing `metadata`/`user_id`, or a
/// non-string `user_id` yields `None` — the metering layer then attributes the
/// request to the explicit `unknown` bucket rather than dropping it. This is
/// purely for *counting*: it never gates the request or issues a key.
pub fn user_id_from_body(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("metadata")?
        .get("user_id")?
        .as_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin() -> Classifier {
        Classifier::default()
    }

    // ---- from_kind ----

    #[test]
    fn from_kind_maps_codex_credential_to_codex_group() {
        assert_eq!(BackendGroup::from_kind("codex"), BackendGroup::Codex);
    }

    #[test]
    fn from_kind_maps_oauth_and_apikey_to_claude_group() {
        assert_eq!(BackendGroup::from_kind("oauth"), BackendGroup::Claude);
        assert_eq!(BackendGroup::from_kind("apikey"), BackendGroup::Claude);
        assert_eq!(
            BackendGroup::from_kind("anything-else"),
            BackendGroup::Claude
        );
    }

    // ---- from_label (inverse of as_str) ----

    #[test]
    fn from_label_is_inverse_of_as_str() {
        for &g in BackendGroup::ALL {
            assert_eq!(BackendGroup::from_label(g.as_str()), g);
        }
    }

    #[test]
    fn from_label_defaults_unknown_to_claude() {
        assert_eq!(BackendGroup::from_label("mystery"), BackendGroup::Claude);
    }

    // ---- builtin codex rules ----

    #[test]
    fn gpt_prefix_routes_to_codex() {
        assert_eq!(builtin().classify(Some("gpt-4o")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("gpt-5")), BackendGroup::Codex);
    }

    #[test]
    fn exact_gpt_5_5_routes_to_codex() {
        assert_eq!(builtin().classify(Some("gpt-5.5")), BackendGroup::Codex);
    }

    #[test]
    fn gpt_5_5_with_context_suffix_still_routes_to_codex() {
        // Claude Code derives the displayed context window from the model-name
        // string client-side; the `[1m]` suffix opts into a larger window and
        // is stripped before the request leaves the client. llmux must
        // still route `gpt-5.5[1m]` to codex (the `gpt-` prefix matches), so a
        // user can get a larger window readout while staying on codex. (req9-B)
        assert_eq!(builtin().classify(Some("gpt-5.5[1m]")), BackendGroup::Codex);
        assert_eq!(
            builtin().classify(Some("gpt-5.5-codex")),
            BackendGroup::Codex
        );
    }

    #[test]
    fn bare_alias_with_context_suffix_still_routes_to_codex() {
        // The bare aliases are EXACT rules, so without the suffix strip
        // `sol[1m]` would match nothing and fall to the default group.
        assert_eq!(builtin().classify(Some("sol[1m]")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("terra[1m]")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("astra[1m]")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("SOL[1M]")), BackendGroup::Codex);
        // Prefix-matched ids are unaffected.
        assert_eq!(
            builtin().classify(Some("gpt-5.6-sol[1m]")),
            BackendGroup::Codex
        );
    }

    #[test]
    fn context_suffix_strip_is_global_across_groups() {
        // The strip is deliberately group-agnostic: `[1m]` is client display
        // metadata that can ride ANY backend's model string, so classification
        // must be identical with and without it.
        assert_eq!(
            builtin().classify(Some("claude-sonnet-5[1m]")),
            BackendGroup::Claude
        );
        assert_eq!(builtin().classify(Some("sonnet[1m]")), BackendGroup::Claude);
        assert_eq!(builtin().classify(Some("grok-4.7[1m]")), BackendGroup::Grok);
        assert_eq!(builtin().classify(Some("grok-4.6[1m]")), BackendGroup::Grok);
        assert_eq!(builtin().classify(Some("grok[1m]")), BackendGroup::Grok);
    }

    #[test]
    fn o_series_prefixes_route_to_codex() {
        assert_eq!(builtin().classify(Some("o1")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("o1-mini")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("o3")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("o3-pro")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("o4-mini")), BackendGroup::Codex);
    }

    #[test]
    fn bare_variant_aliases_route_to_codex() {
        // The bare variant aliases resolve upstream to the latest gpt
        // generation of that variant; routing classifies them to codex.
        assert_eq!(builtin().classify(Some("sol")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("terra")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("luna")), BackendGroup::Codex);
        // `astra` is the astra-variant alias (gpt-6.3-astra since
        // 2026-12-13, gpt-6.2-astra from 2026-11-18, gpt-6-astra before).
        assert_eq!(builtin().classify(Some("astra")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("gpt-6-astra")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("gpt-6")), BackendGroup::Codex);
        // `terra`'s owner since 2026-11-10, `sol`'s since 2026-11-18 and
        // `astra`'s since 2026-12-13 ride the `gpt-` prefix, `[1m]` twins and
        // the bare `gpt-6.2` / `gpt-6.3` generation ids included — no per-id
        // rule needed.
        for model in [
            "gpt-6.1-terra",
            "gpt-6.1-terra[1m]",
            "gpt-6.2",
            "gpt-6.2-sol",
            "gpt-6.2-sol[1m]",
            "gpt-6.2-astra",
            "gpt-6.2-astra[1m]",
            "gpt-6.3",
            "gpt-6.3[1m]",
            "gpt-6.3-astra",
            "gpt-6.3-astra[1m]",
            "GPT-6.3-ASTRA",
        ] {
            assert_eq!(
                builtin().classify(Some(model)),
                BackendGroup::Codex,
                "{model}"
            );
        }
        // Exact, case-insensitive like the rest.
        assert_eq!(builtin().classify(Some("SOL")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("ASTRA")), BackendGroup::Codex);
        // Not a substring rule: a name merely containing "sol"/"astra" is
        // unaffected.
        assert_eq!(
            builtin().classify(Some("solar-flare")),
            BackendGroup::Claude
        );
        assert_eq!(
            builtin().classify(Some("claude-astral")),
            BackendGroup::Claude
        );
    }

    #[test]
    fn codex_substring_routes_to_codex() {
        assert_eq!(builtin().classify(Some("codex")), BackendGroup::Codex);
        assert_eq!(
            builtin().classify(Some("some-codex-model")),
            BackendGroup::Codex
        );
    }

    // ---- builtin claude rules ----

    #[test]
    fn claude_families_route_to_claude() {
        assert_eq!(
            builtin().classify(Some("claude-sonnet-4-5")),
            BackendGroup::Claude
        );
        assert_eq!(builtin().classify(Some("opus")), BackendGroup::Claude);
        assert_eq!(builtin().classify(Some("opus-4-1")), BackendGroup::Claude);
        assert_eq!(builtin().classify(Some("sonnet")), BackendGroup::Claude);
        assert_eq!(builtin().classify(Some("haiku")), BackendGroup::Claude);
        assert_eq!(builtin().classify(Some("fable-5")), BackendGroup::Claude);
    }

    // ---- case-insensitivity ----

    #[test]
    fn classification_is_case_insensitive() {
        assert_eq!(builtin().classify(Some("GPT-5.5")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("Gpt-4O")), BackendGroup::Codex);
        assert_eq!(builtin().classify(Some("OPUS")), BackendGroup::Claude);
        assert_eq!(
            builtin().classify(Some("Claude-Sonnet-4-5")),
            BackendGroup::Claude
        );
        assert_eq!(builtin().classify(Some("CODEX")), BackendGroup::Codex);
    }

    #[test]
    fn classify_is_case_insensitive() {
        let c = builtin();
        assert_eq!(c.classify(Some("OPUS")), BackendGroup::Claude);
        assert_eq!(c.classify(Some("Grok-4.5")), BackendGroup::Grok);
    }

    // ---- whitespace tolerance (agrees with catalog::resolve_claude_alias) ----

    #[test]
    fn classify_trims_whitespace_before_matching() {
        let c = builtin();
        assert_eq!(c.classify(Some("  opus  ")), BackendGroup::Claude);
        assert_eq!(c.classify(Some("\topus")), BackendGroup::Claude);
        assert_eq!(c.classify(Some("  gpt-5.6-sol ")), BackendGroup::Codex);
        assert_eq!(c.classify(Some("  grok-4.5")), BackendGroup::Grok);

        // The claude assertions above would also pass by luck of the default
        // group being claude. Re-run them with a non-claude default so the
        // padded alias must match the CLAUDE RULE, not the fallback.
        let grok_default = Classifier::from_config(&[], &[], &[], &[], &[], "grok");
        assert_eq!(
            grok_default.classify(Some("  opus  ")),
            BackendGroup::Claude,
            "padded claude alias must route by rule, not by default_group"
        );
        assert_eq!(
            grok_default.classify(Some("\topus")),
            BackendGroup::Claude,
            "padded claude alias must route by rule, not by default_group"
        );
    }

    // ---- None / unknown → default fallback ----

    #[test]
    fn none_model_routes_to_default_group() {
        assert_eq!(builtin().classify(None), BackendGroup::Claude);
    }

    #[test]
    fn unknown_model_falls_back_to_claude() {
        assert_eq!(builtin().classify(Some("llama-3")), BackendGroup::Claude);
        assert_eq!(
            builtin().classify(Some("mistral-large")),
            BackendGroup::Claude
        );
        assert_eq!(builtin().classify(Some("")), BackendGroup::Claude);
    }

    // ---- first-match-wins (codex checked before claude) ----

    #[test]
    fn codex_rule_wins_when_both_could_match() {
        // A contrived name containing both a codex substring and a claude
        // prefix: codex rules are evaluated first, so it routes to codex.
        assert_eq!(
            builtin().classify(Some("claude-codex-hybrid")),
            BackendGroup::Codex,
            "codex substring is matched before the claude prefix"
        );
    }

    // ---- config override beats builtin ----

    // ---- C2: grok routing ----

    #[test]
    fn c2_grok_prefix_routes_grok_and_others_unchanged() {
        let c = builtin();
        assert_eq!(c.classify(Some("grok-4.5")), BackendGroup::Grok);
        assert_eq!(c.classify(Some("GROK-BUILD-0.1")), BackendGroup::Grok);
        assert_eq!(c.classify(Some("gpt-5.6-sol")), BackendGroup::Codex);
        assert_eq!(c.classify(Some("claude-sonnet-5")), BackendGroup::Claude);
        assert_eq!(c.classify(Some("mystery-model")), BackendGroup::Claude);
        assert_eq!(c.classify(None), BackendGroup::Claude);
    }

    #[test]
    fn c2_grok_kind_and_label_round_trip() {
        assert_eq!(BackendGroup::from_kind("grok"), BackendGroup::Grok);
        assert_eq!(BackendGroup::Grok.as_str(), "grok");
        assert_eq!(BackendGroup::from_label("grok"), BackendGroup::Grok);
        assert_eq!(
            BackendGroup::ALL,
            &[
                BackendGroup::Claude,
                BackendGroup::Codex,
                BackendGroup::Grok,
                BackendGroup::OpenRouter,
                BackendGroup::Gemini
            ]
        );
    }

    #[test]
    fn openrouter_kind_and_label_round_trip() {
        assert_eq!(
            BackendGroup::from_kind("openrouter"),
            BackendGroup::OpenRouter
        );
        assert_eq!(BackendGroup::OpenRouter.as_str(), "openrouter");
        assert_eq!(
            BackendGroup::from_label("openrouter"),
            BackendGroup::OpenRouter
        );
        // OpenRouter is ordered LAST so the representative group stays Claude
        // and the `on_empty_group` fallback scan order is unchanged.
        assert!(BackendGroup::Grok < BackendGroup::OpenRouter);
        assert_eq!(
            BackendGroup::ALL.iter().min(),
            Some(&BackendGroup::Claude),
            "claude must remain the representative group"
        );
    }

    #[test]
    fn openrouter_builtin_rules_classify_the_or_family() {
        let c = Classifier::default();
        for model in [
            "or-nemotron-3-ultra",
            "or-gemma-4-31b",
            "or-free",
            // The verbatim escape hatch: a full vendor slug behind `or-`.
            "or-google/gemma-4-26b-a4b-it:free",
            // OpenRouter's own router slug, named without the `or-` prefix.
            "openrouter/free",
        ] {
            assert_eq!(
                c.classify(Some(model)),
                BackendGroup::OpenRouter,
                "{model} must route to the openrouter group"
            );
        }
        // Bare family alias + the classifier's whitespace/case/[1m] handling.
        assert_eq!(c.classify(Some("or")), BackendGroup::OpenRouter);
        assert_eq!(c.classify(Some("  OR  ")), BackendGroup::OpenRouter);
        assert_eq!(
            c.classify(Some("or-nemotron-3-ultra[1m]")),
            BackendGroup::OpenRouter
        );
    }

    /// The escape hatch names REAL upstream slugs, and some of them contain
    /// another family's marker. `or-openai/gpt-5-codex` is a valid OpenRouter
    /// model whose slug contains "codex" — codex's builtin rule is a greedy
    /// `Substring("codex")`, so without openrouter being checked FIRST it is
    /// routed to the ChatGPT backend, which has never heard of it.
    #[test]
    fn explicit_or_prefix_beats_codex_greedy_substring() {
        let c = Classifier::default();
        for model in [
            "or-openai/gpt-5-codex",
            "or-codex-something",
            // …and the other families' markers, for the same reason.
            "or-anthropic/claude-sonnet-4",
            "or-x-ai/grok-3",
            "or-openai/gpt-oss-120b",
        ] {
            assert_eq!(
                c.classify(Some(model)),
                BackendGroup::OpenRouter,
                "{model} is an OpenRouter slug, not another family's"
            );
        }
        // The other families keep their own ids — the `or-` anchor is what
        // decides, not the presence of a vendor name.
        assert_eq!(c.classify(Some("gpt-5-codex")), BackendGroup::Codex);
        assert_eq!(c.classify(Some("codex-mini")), BackendGroup::Codex);
        assert_eq!(c.classify(Some("claude-sonnet-4")), BackendGroup::Claude);
        assert_eq!(c.classify(Some("grok-4.6")), BackendGroup::Grok);
    }

    #[test]
    fn openrouter_rules_are_disjoint_from_the_other_builtin_families() {
        // The claim made in `builtin_openrouter_rules`'s doc comment, made
        // mechanical: no existing family's model may be captured by the `or-`
        // rules, and no `or-` model may be captured by an existing family.
        // The `o1`/`o3`/`o4` codex prefixes are the near-miss worth pinning —
        // they are PREFIXES, not an `o*` wildcard, so `or-…` never matches.
        let c = Classifier::default();
        for (model, expected) in [
            ("claude-opus-5-5", BackendGroup::Claude),
            ("claude-opus-5", BackendGroup::Claude),
            ("opus", BackendGroup::Claude),
            ("fable", BackendGroup::Claude),
            ("gpt-5.6-sol", BackendGroup::Codex),
            ("gpt-6-astra", BackendGroup::Codex),
            ("o3-mini", BackendGroup::Codex),
            ("o1", BackendGroup::Codex),
            ("sol", BackendGroup::Codex),
            ("astra", BackendGroup::Codex),
            ("grok-4.7", BackendGroup::Grok),
            ("grok-4.6", BackendGroup::Grok),
            ("grok", BackendGroup::Grok),
        ] {
            assert_eq!(
                c.classify(Some(model)),
                expected,
                "{model} must NOT be captured by the openrouter rules"
            );
        }
        // And the reverse direction: an `or-` id is claimed by nobody else,
        // which is what makes the check order in `classify` irrelevant here.
        assert_eq!(
            c.classify(Some("or-nemotron-3-ultra")),
            BackendGroup::OpenRouter
        );
    }

    #[test]
    fn config_openrouter_list_replaces_builtin() {
        let c = Classifier::from_config(&[], &[], &[], &["free-".to_string()], &[], "claude");
        assert_eq!(c.classify(Some("free-model-1")), BackendGroup::OpenRouter);
        assert_eq!(
            c.classify(Some("or-nemotron-3-ultra")),
            BackendGroup::Claude,
            "builtin or- prefix dropped when config provides its own openrouter list"
        );
    }

    #[test]
    fn openrouter_can_be_the_default_group() {
        let c = Classifier::from_config(&[], &[], &[], &[], &[], "openrouter");
        assert_eq!(c.classify(None), BackendGroup::OpenRouter);
        assert_eq!(
            c.classify(Some("totally-unknown")),
            BackendGroup::OpenRouter
        );
        // A recognized family still wins over the default.
        assert_eq!(c.classify(Some("claude-opus-5")), BackendGroup::Claude);
        assert_eq!(
            c.classify(Some("claude-opus-5-5[1m]")),
            BackendGroup::Claude
        );
    }

    // ---- G1: gemini routing (docs/gemini/spec.md §R1) ----

    #[test]
    fn g1_gemini_kind_label_and_order() {
        assert_eq!(BackendGroup::from_kind("gemini"), BackendGroup::Gemini);
        assert_eq!(BackendGroup::Gemini.as_str(), "gemini");
        assert_eq!(BackendGroup::from_label("gemini"), BackendGroup::Gemini);
        // Appended LAST: the representative group and the fallback scan order
        // of the four older groups do not move.
        assert!(BackendGroup::OpenRouter < BackendGroup::Gemini);
        assert_eq!(BackendGroup::ALL.last(), Some(&BackendGroup::Gemini));
        assert_eq!(BackendGroup::ALL.iter().min(), Some(&BackendGroup::Claude));
        // A translator with no count_tokens sibling upstream.
        assert!(BackendGroup::Gemini.needs_body_translation());
        assert!(BackendGroup::Gemini.serves_messages_only());
    }

    #[test]
    fn g1_gemini_builtin_rules_classify_the_family() {
        let c = builtin();
        for model in [
            "gemini",
            "gemini-3.8-flash",
            "gemini-3.8-flash-high",
            "gemini-3.8-flash-medium",
            "gemini-3.8-flash-low",
            "gemini-3.8-flash-high[1m]",
            "gemini-4-argon",
            "gemini-4-argon[1m]",
            "GEMINI-4-ARGON",
            "argon",
            "ARGON",
            "argon[1m]",
            "  gemini  ",
            "gemini-4-neon",
            "gemini-4-neon[1m]",
            "gemini-4-neon-xhigh",
            "gemini-4-carbon-high",
            "gemini-4-hydrogen[1m]",
            "neon",
            " NEON ",
            "neon[1m]",
            "carbon",
            "carbon[1m]",
            "hydrogen",
            "Hydrogen[1M]",
            // Gemini Helium (GA 2026-12-18): the prefix covers its level ids,
            // the bare alias needs its own exact rule.
            "gemini-helium-high",
            "gemini-helium-xhigh[1m]",
            "helium",
            " HELIUM ",
            "helium[1m]",
        ] {
            assert_eq!(
                c.classify(Some(model)),
                BackendGroup::Gemini,
                "{model} must route to the gemini group"
            );
        }
        // The element aliases are EXACT, not substring or prefix rules.
        for look_alike in [
            "argonaut",
            "claude-argon",
            "neon-sign",
            "carbonara",
            "hydrogenic",
            "heliumx",
            "helium-3",
        ] {
            assert_eq!(
                c.classify(Some(look_alike)),
                BackendGroup::Claude,
                "{look_alike} is not a gemini alias"
            );
        }
    }

    /// Every alias the curated gemini rows advertise routes to the gemini
    /// group, so a catalog alias can never land on another backend.
    #[test]
    fn g1_every_gemini_catalog_alias_routes_to_gemini() {
        let c = Classifier::from_config(&[], &[], &[], &[], &[], "codex");
        for &(_, aliases, ..) in crate::catalog::GEMINI_MODELS {
            for alias in aliases {
                assert_eq!(c.classify(Some(alias)), BackendGroup::Gemini, "{alias}");
                assert_eq!(
                    c.classify(Some(&format!("{alias}[1m]"))),
                    BackendGroup::Gemini,
                    "{alias}[1m]"
                );
            }
        }
    }

    #[test]
    fn g1_gemini_rules_are_disjoint_from_the_other_builtin_families() {
        // Neither direction may overlap: no other family's id lands on gemini,
        // and no gemini id lands on another family. Checked with a NON-claude
        // default group so an id that matched no rule cannot pass by luck of
        // the fallback.
        let c = Classifier::from_config(&[], &[], &[], &[], &[], "codex");
        for (model, expected) in [
            ("claude-opus-5-5", BackendGroup::Claude),
            ("claude-haiku-5-5[1m]", BackendGroup::Claude),
            ("opus", BackendGroup::Claude),
            ("sonnet", BackendGroup::Claude),
            ("haiku", BackendGroup::Claude),
            ("fable", BackendGroup::Claude),
            ("gpt-6.1-sol", BackendGroup::Codex),
            ("gpt-6-astra[1m]", BackendGroup::Codex),
            ("o3-mini", BackendGroup::Codex),
            ("sol", BackendGroup::Codex),
            ("astra", BackendGroup::Codex),
            ("luna", BackendGroup::Codex),
            ("terra", BackendGroup::Codex),
            ("grok-4.7", BackendGroup::Grok),
            ("grok", BackendGroup::Grok),
            ("or-nemotron-3-ultra", BackendGroup::OpenRouter),
            ("or", BackendGroup::OpenRouter),
            ("openrouter/free", BackendGroup::OpenRouter),
            // OpenRouter's Google slugs stay OpenRouter's: the `or-` anchor
            // is checked first.
            ("or-google/gemini-3-flash", BackendGroup::OpenRouter),
            ("or-gemma-4-31b", BackendGroup::OpenRouter),
        ] {
            assert_eq!(
                c.classify(Some(model)),
                expected,
                "{model} must NOT be captured by the gemini rules"
            );
        }

        // Reverse direction, rule by rule: no other family's builtin rule
        // matches a gemini id.
        let others: Vec<Rule> = builtin_codex_rules()
            .into_iter()
            .chain(builtin_claude_rules())
            .chain(builtin_grok_rules())
            .chain(builtin_openrouter_rules())
            .collect();
        for model in [
            "gemini",
            "gemini-3.8-flash-high",
            "gemini-3.8-flash-low",
            "gemini-4-argon",
            "gemini-4-neon-xhigh",
            "argon",
            "neon",
            "carbon",
            "hydrogen",
            "helium",
            "gemini-helium-xhigh",
        ] {
            assert!(
                !others.iter().any(|r| r.matches(model)),
                "{model} is matched by a non-gemini builtin rule"
            );
        }
    }

    #[test]
    fn g1_config_gemini_list_replaces_builtin() {
        let c = Classifier::from_config(&[], &[], &[], &[], &["=bard".to_string()], "claude");
        assert_eq!(c.classify(Some("bard")), BackendGroup::Gemini);
        assert_eq!(
            c.classify(Some("gemini-3.8-flash-high")),
            BackendGroup::Claude,
            "builtin gemini prefix dropped when config provides its own gemini list"
        );
        for alias in ["argon", "neon", "carbon", "hydrogen", "helium"] {
            assert_eq!(
                c.classify(Some(alias)),
                BackendGroup::Claude,
                "builtin {alias} rule dropped too"
            );
        }
        // An empty list keeps the builtins.
        let c = Classifier::from_config(&[], &[], &[], &[], &[], "claude");
        for alias in ["argon", "neon", "carbon", "hydrogen", "helium"] {
            assert_eq!(c.classify(Some(alias)), BackendGroup::Gemini, "{alias}");
        }
    }

    #[test]
    fn g1_gemini_can_be_the_default_group() {
        let c = Classifier::from_config(&[], &[], &[], &[], &[], "gemini");
        assert_eq!(c.classify(None), BackendGroup::Gemini);
        assert_eq!(c.classify(Some("mystery-model")), BackendGroup::Gemini);
        assert_eq!(c.classify(Some("opus")), BackendGroup::Claude);
    }

    #[test]
    fn c2_config_grok_list_replaces_builtin() {
        let c = Classifier::from_config(&[], &[], &["mega-".to_string()], &[], &[], "claude");
        assert_eq!(c.classify(Some("mega-1")), BackendGroup::Grok);
        assert_eq!(
            c.classify(Some("grok-4.5")),
            BackendGroup::Claude,
            "builtin grok prefix dropped when config provides its own grok list"
        );
    }

    #[test]
    fn c2_default_group_grok_parses() {
        let c = Classifier::from_config(&[], &[], &[], &[], &[], "grok");
        assert_eq!(c.classify(None), BackendGroup::Grok);
    }

    #[test]
    fn config_codex_list_replaces_builtin() {
        // Config says ONLY "wizard-" is codex; gpt-5.5 is no longer codex.
        let c = Classifier::from_config(&[], &["wizard-".to_string()], &[], &[], &[], "claude");
        assert_eq!(c.classify(Some("wizard-7b")), BackendGroup::Codex);
        assert_eq!(
            c.classify(Some("gpt-5.5")),
            BackendGroup::Claude,
            "builtin gpt- rule dropped when config provides its own codex list"
        );
    }

    #[test]
    fn config_claude_list_replaces_builtin() {
        let c = Classifier::from_config(&["acme-".to_string()], &[], &[], &[], &[], "claude");
        assert_eq!(c.classify(Some("acme-1")), BackendGroup::Claude);
        // opus is no longer a claude model under the override; with no codex
        // match it falls back to the default group (claude).
        assert_eq!(c.classify(Some("opus")), BackendGroup::Claude);
        // gpt-5.5 still matches the builtin codex list (codex list empty →
        // builtins kept).
        assert_eq!(c.classify(Some("gpt-5.5")), BackendGroup::Codex);
    }

    #[test]
    fn config_can_move_a_model_across_groups() {
        // Make "opus" a CODEX model via config — config override wins over
        // the builtin claude prefix.
        let c = Classifier::from_config(&[], &["=opus".to_string()], &[], &[], &[], "claude");
        assert_eq!(c.classify(Some("opus")), BackendGroup::Codex);
    }

    #[test]
    fn config_substring_and_exact_tokens_parse() {
        let c = Classifier::from_config(
            &[],
            &["~special".to_string(), "=exact-model".to_string()],
            &[],
            &[],
            &[],
            "claude",
        );
        assert_eq!(c.classify(Some("my-special-build")), BackendGroup::Codex);
        assert_eq!(c.classify(Some("exact-model")), BackendGroup::Codex);
        assert_eq!(
            c.classify(Some("exact-model-2")),
            BackendGroup::Claude,
            "exact rule does not match a longer string"
        );
    }

    #[test]
    fn config_default_group_codex_changes_fallback() {
        let c = Classifier::from_config(&[], &[], &[], &[], &[], "codex");
        assert_eq!(
            c.classify(None),
            BackendGroup::Codex,
            "absent model routes to the configured default"
        );
        assert_eq!(
            c.classify(Some("llama-3")),
            BackendGroup::Codex,
            "unknown model routes to the configured default"
        );
        // Explicit matches still win over the default.
        assert_eq!(c.classify(Some("opus")), BackendGroup::Claude);
    }

    // ---- model_from_body ----

    #[test]
    fn model_from_body_extracts_string_model() {
        assert_eq!(
            model_from_body(br#"{"model":"gpt-5.5","messages":[]}"#).as_deref(),
            Some("gpt-5.5")
        );
    }

    #[test]
    fn model_from_body_tolerates_missing_or_non_string_model() {
        assert_eq!(model_from_body(br#"{"messages":[]}"#), None);
        assert_eq!(model_from_body(br#"{"model":123}"#), None);
    }

    #[test]
    fn model_from_body_tolerates_non_json() {
        assert_eq!(model_from_body(b"not json at all"), None);
        assert_eq!(model_from_body(b""), None);
    }

    // ---- is_fable_model (central Fable classifier, fable-usage W2) ----

    #[test]
    fn is_fable_model_matches_fable_family_case_insensitively() {
        assert!(is_fable_model(Some("fable-5")));
        assert!(is_fable_model(Some("Fable")));
        assert!(is_fable_model(Some("FABLE-5-20251001")));
        // Vendor-prefixed variant is still recognized (contains, not prefix).
        assert!(is_fable_model(Some("claude-fable-5")));
        // The 5.1 generation and its `[1m]` catalog id (2026-09-02 roll).
        assert!(is_fable_model(Some("claude-fable-5-1")));
        assert!(is_fable_model(Some("claude-fable-5-1[1m]")));
        // The 5.2 generation and its `[1m]` catalog id (2026-11-10 roll).
        assert!(is_fable_model(Some("claude-fable-5-2")));
        assert!(is_fable_model(Some("claude-fable-5-2[1m]")));
        assert!(is_fable_model(Some("fable-5-2")));
    }

    #[test]
    fn is_fable_model_rejects_non_fable_and_absent_models() {
        assert!(!is_fable_model(Some("claude-haiku-4-5-20251001")));
        assert!(!is_fable_model(Some("claude-sonnet-4-5")));
        assert!(!is_fable_model(Some("gpt-5.5")));
        assert!(!is_fable_model(Some("")));
        // No model in the body must NOT be treated as Fable-scoped.
        assert!(!is_fable_model(None));
    }

    #[test]
    fn fable_scope_label_is_the_upstream_display_name() {
        // The label used to key Fable-scoped cooldowns must equal the usage
        // poll's `scope.model.display_name` (`.prd/13` §Carrier 1).
        assert_eq!(FABLE_SCOPE_LABEL, "Fable");
    }

    // ---- user_id_from_body (issue #32 metering identity) ----

    #[test]
    fn user_id_from_body_extracts_metadata_user_id() {
        assert_eq!(
            user_id_from_body(br#"{"model":"x","metadata":{"user_id":"acct_abc"}}"#).as_deref(),
            Some("acct_abc")
        );
    }

    #[test]
    fn user_id_from_body_tolerates_missing_metadata_or_user_id() {
        // No metadata block at all.
        assert_eq!(user_id_from_body(br#"{"model":"x"}"#), None);
        // metadata present but no user_id.
        assert_eq!(user_id_from_body(br#"{"metadata":{"foo":"bar"}}"#), None);
        // user_id present but not a string.
        assert_eq!(user_id_from_body(br#"{"metadata":{"user_id":42}}"#), None);
    }

    #[test]
    fn user_id_from_body_tolerates_non_json() {
        assert_eq!(user_id_from_body(b"not json at all"), None);
        assert_eq!(user_id_from_body(b""), None);
    }
}
