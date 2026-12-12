//! The frozen `bab5024` validation route catalog.
//!
//! `data/catalog.json` is a one-time export of
//! `src/gitee_key_scan/verification/registry.py::all_provider_routes()` from
//! the Python baseline (`bab5024`). It is a *fact*, not configuration: this
//! module only parses it, indexes it and derives the counts the design and
//! SPEC pin (322 routes / 77 providers / 63 presets / 68 region plans /
//! 307 supported + 15 special / 16 region providers).
//!
//! The parser deliberately does not normalise URLs, reorder routes, synthesise
//! routes or apply provider aliases. Every route keeps the Python value
//! verbatim, including `{WorkspaceId}` placeholders and trailing slashes.
//! Selection builds on top of this module (`crate::select`) but never mutates
//! the catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use akc_keyrules::canonical_family_or_self;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Raw bytes of the frozen catalog, compiled into the binary.
pub const CATALOG_JSON: &str = include_str!("../data/catalog.json");

/// Route count frozen from the Python export.
pub const FROZEN_ROUTE_COUNT: usize = 322;

fn default_adapter_version() -> String {
    "v2".to_owned()
}

/// A keyed probe protocol.
///
/// `multi_field` is the Python registry's escape hatch for providers without a
/// single keyed endpoint; such a route has no `base_url` and can never be
/// probed directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Protocol {
    /// OpenAI-compatible `POST {base_url}` chat completion.
    #[serde(rename = "openai_chat")]
    OpenAiChat,
    /// OpenAI Responses API.
    #[serde(rename = "responses")]
    Responses,
    /// Anthropic Messages API.
    #[serde(rename = "anthropic")]
    Anthropic,
    /// Google Gemini `generateContent`.
    #[serde(rename = "gemini")]
    Gemini,
    /// Provider-specific "decision" endpoint (Magpie decision presets).
    #[serde(rename = "decision")]
    Decision,
    /// No keyed endpoint; the credential needs additional fields.
    #[serde(rename = "multi_field")]
    MultiField,
}

impl Protocol {
    /// Every protocol in catalog order.
    pub const ALL: [Protocol; 6] = [
        Protocol::OpenAiChat,
        Protocol::Responses,
        Protocol::Anthropic,
        Protocol::Gemini,
        Protocol::Decision,
        Protocol::MultiField,
    ];

    /// The five probeable protocols (everything except `multi_field`).
    pub const KEYED: [Protocol; 5] = [
        Protocol::OpenAiChat,
        Protocol::Responses,
        Protocol::Anthropic,
        Protocol::Gemini,
        Protocol::Decision,
    ];

    /// The string stored in `catalog.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Protocol::OpenAiChat => "openai_chat",
            Protocol::Responses => "responses",
            Protocol::Anthropic => "anthropic",
            Protocol::Gemini => "gemini",
            Protocol::Decision => "decision",
            Protocol::MultiField => "multi_field",
        }
    }

    /// Whether this protocol has a directly probeable endpoint.
    pub const fn is_keyed(self) -> bool {
        !matches!(self, Protocol::MultiField)
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Error returned when a string is not one of the frozen protocol names.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("unknown route protocol: {0}")]
pub struct UnknownProtocol(pub String);

impl FromStr for Protocol {
    type Err = UnknownProtocol;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "openai_chat" => Ok(Protocol::OpenAiChat),
            "responses" => Ok(Protocol::Responses),
            "anthropic" => Ok(Protocol::Anthropic),
            "gemini" => Ok(Protocol::Gemini),
            "decision" => Ok(Protocol::Decision),
            "multi_field" => Ok(Protocol::MultiField),
            other => Err(UnknownProtocol(other.to_owned())),
        }
    }
}

/// Where a route came from.
///
/// The frozen catalog only contains `official` and `relay`. `manual` exists for
/// the runtime-composed route described by DESIGN §5.4; it is never present in
/// `catalog.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RouteOrigin {
    /// Vendor-operated endpoint.
    #[serde(rename = "official")]
    Official,
    /// Relay / proxy preset from the Magpie registry.
    #[serde(rename = "relay")]
    Relay,
    /// Runtime-only route for a user-supplied endpoint.
    #[serde(rename = "manual")]
    Manual,
}

impl RouteOrigin {
    /// The string stored in `catalog.json` / `credentialroute.route_origin`.
    pub const fn as_str(self) -> &'static str {
        match self {
            RouteOrigin::Official => "official",
            RouteOrigin::Relay => "relay",
            RouteOrigin::Manual => "manual",
        }
    }
}

impl fmt::Display for RouteOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One route, field-for-field identical to Python's `RouteSpec`.
///
/// The field declaration order is also the JSON property order used by
/// `catalog.json`; serialising a route reproduces that file's shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteSpec {
    /// Provider id (`openai`, `bedrock-mantle`, ...).
    pub provider_id: String,
    /// Canonical family (`akc_keyrules::canonical_family_or_self`).
    pub family: String,
    /// Magpie preset id; Python writes the provider id here for every route.
    pub preset_id: String,
    /// Magpie region id; empty for base/preset routes.
    #[serde(default)]
    pub region: String,
    /// Region display name, preset kind, or region id; empty for 14 native specs.
    #[serde(default)]
    pub plan: String,
    /// Probe protocol.
    pub protocol: Protocol,
    /// Keyed endpoint; empty only for `multi_field`.
    #[serde(default)]
    pub base_url: String,
    /// Model/auth endpoint used for authentication evidence.
    #[serde(default)]
    pub auth_endpoint: String,
    /// Model-list endpoint.
    #[serde(default)]
    pub models_endpoint: String,
    /// Whether the model list is public (no key required).
    #[serde(default)]
    pub models_unauthenticated: bool,
    /// Python's `spec.supported and protocol != "multi_field" and base_url`.
    pub supported: bool,
    /// Official or relay origin.
    pub route_origin: RouteOrigin,
    /// Adapter schema version, frozen at `v2`.
    #[serde(default = "default_adapter_version")]
    pub adapter_version: String,
}

impl RouteSpec {
    /// Whether this route needs extra credential fields instead of a single key.
    pub fn is_multi_field(&self) -> bool {
        self.protocol == Protocol::MultiField
    }

    /// Whether a key can actually be sent to this route.
    ///
    /// This is the probe gate: the route must be `supported`, keyed, and carry
    /// a non-empty `base_url`.
    pub fn is_probeable(&self) -> bool {
        self.supported && self.protocol.is_keyed() && !self.base_url.is_empty()
    }

    /// The five-field identity Python's registry uses for deduplication.
    pub fn dedup_key(&self) -> (&str, &str, &str, &str, &str) {
        (
            &self.provider_id,
            &self.region,
            &self.plan,
            self.protocol.as_str(),
            &self.base_url,
        )
    }

    /// The three endpoint fields, in catalog declaration order.
    pub fn endpoint_urls(&self) -> [&str; 3] {
        [&self.base_url, &self.auth_endpoint, &self.models_endpoint]
    }

    /// Host of `base_url`, lowercased, when one can be extracted.
    pub fn base_host(&self) -> Option<&str> {
        url_host(&self.base_url)
    }
}

/// Return the lowercased host of an absolute URL.
///
/// This is a deliberately small replacement for Python's `urlsplit().netloc`:
/// the catalog only contains `scheme://host[:port]/path` URLs, so a full RFC
/// 3986 parser would add a dependency without changing a single result.
pub fn url_host(value: &str) -> Option<&str> {
    let (_, rest) = value.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    if host.is_empty() { None } else { Some(host) }
}

/// Return the path of an absolute URL, without query or fragment.
///
/// Like Python's `urlsplit().path`; an empty string is returned for a host-only
/// URL.
pub fn url_path(value: &str) -> &str {
    let rest = match value.split_once("://") {
        Some((_, rest)) => rest,
        None => return value.split(['?', '#']).next().unwrap_or_default(),
    };
    match rest.find('/') {
        Some(index) => rest[index..].split(['?', '#']).next().unwrap_or_default(),
        None => "",
    }
}

/// Counts and distributions derived from one catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogStats {
    /// Number of routes.
    pub routes: usize,
    /// Distinct `provider_id` values.
    pub providers: usize,
    /// Distinct `family` values.
    pub families: usize,
    /// Magpie preset providers: base `vendor`/`relay`/`local` routes plus
    /// region-only presets, excluding the `volcengine_ark` alias.
    pub presets: usize,
    /// Distinct `(provider_id, region, plan)` with a non-empty region.
    pub region_plans: usize,
    /// Providers carrying at least one region plan.
    pub region_providers: usize,
    /// Routes with a non-empty region (protocol-expanded rows).
    pub region_routes: usize,
    /// Routes with `supported == true`.
    pub supported: usize,
    /// Routes with `supported == false`.
    pub special: usize,
    /// Routes whose model listing is public.
    pub models_unauthenticated: usize,
    /// Route count per protocol.
    pub protocols: BTreeMap<String, usize>,
    /// Route count per origin.
    pub route_origins: BTreeMap<String, usize>,
    /// Route count per adapter version.
    pub adapter_versions: BTreeMap<String, usize>,
}

/// Errors from parsing a catalog document.
#[derive(Debug, Error)]
pub enum CatalogError {
    /// The JSON is malformed or a route does not match the 13-field schema.
    #[error("route catalog is invalid: {0}")]
    Json(#[from] serde_json::Error),
    /// Two routes share the registry's five-field dedup key.
    #[error("duplicate route dedup key: {0}")]
    DuplicateRoute(String),
}

/// An immutable, indexed route catalog.
#[derive(Debug, Clone)]
pub struct Catalog {
    routes: Vec<RouteSpec>,
    by_provider: BTreeMap<String, Vec<usize>>,
    by_family: BTreeMap<String, Vec<usize>>,
    stats: CatalogStats,
}

impl Catalog {
    /// Parse and index a catalog JSON document.
    pub fn from_json(json: &str) -> Result<Self, CatalogError> {
        let routes: Vec<RouteSpec> = serde_json::from_str(json)?;
        let mut by_provider: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut by_family: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut seen: BTreeSet<(String, String, String, String, String)> = BTreeSet::new();
        for (index, route) in routes.iter().enumerate() {
            let key = (
                route.provider_id.clone(),
                route.region.clone(),
                route.plan.clone(),
                route.protocol.as_str().to_owned(),
                route.base_url.clone(),
            );
            if !seen.insert(key.clone()) {
                return Err(CatalogError::DuplicateRoute(format!(
                    "{}|{}|{}|{}|{}",
                    key.0, key.1, key.2, key.3, key.4
                )));
            }
            by_provider
                .entry(route.provider_id.clone())
                .or_default()
                .push(index);
            by_family
                .entry(route.family.clone())
                .or_default()
                .push(index);
        }
        let stats = CatalogStats::derive(&routes);
        Ok(Self {
            routes,
            by_provider,
            by_family,
            stats,
        })
    }

    /// Every route, in the frozen export order.
    pub fn routes(&self) -> &[RouteSpec] {
        &self.routes
    }

    /// Number of routes.
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    /// Whether the catalog is empty (only possible for a hand-built document).
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Derived counts pinned by DESIGN §2.2 and §5.4.
    pub fn stats(&self) -> &CatalogStats {
        &self.stats
    }

    /// Routes for one provider, in catalog order.
    pub fn provider_routes(&self, provider_id: &str) -> Vec<&RouteSpec> {
        self.by_provider
            .get(provider_id)
            .into_iter()
            .flatten()
            .map(|index| &self.routes[*index])
            .collect()
    }

    /// Routes for one family, canonicalising the argument first.
    ///
    /// Python resolves aliases (`dashscope` → `qwen`); an unknown family falls
    /// back to its lowercased self, exactly like `canonical_family_or_self`.
    pub fn routes_for_family(&self, family: &str) -> Vec<&RouteSpec> {
        let canonical = canonical_family_or_self(family);
        self.by_family
            .get(&canonical)
            .into_iter()
            .flatten()
            .map(|index| &self.routes[*index])
            .collect()
    }

    /// Every provider id, sorted.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.by_provider.keys().map(String::as_str)
    }

    /// Every family, sorted.
    pub fn families(&self) -> impl Iterator<Item = &str> {
        self.by_family.keys().map(String::as_str)
    }
}

impl CatalogStats {
    fn derive(routes: &[RouteSpec]) -> Self {
        let providers: BTreeSet<&str> = routes.iter().map(|r| r.provider_id.as_str()).collect();
        let families: BTreeSet<&str> = routes.iter().map(|r| r.family.as_str()).collect();
        let region_providers: BTreeSet<&str> = routes
            .iter()
            .filter(|r| !r.region.is_empty())
            .map(|r| r.provider_id.as_str())
            .collect();
        let kind_plan_providers: BTreeSet<&str> = routes
            .iter()
            .filter(|r| matches!(r.plan.as_str(), "vendor" | "relay" | "local"))
            .map(|r| r.provider_id.as_str())
            .collect();
        // `volcengine_ark` is a native alias whose region specs are copied from
        // `volcengine`; Python does not count it among the 63 Magpie presets.
        let region_only_presets: BTreeSet<&str> = region_providers
            .difference(&kind_plan_providers)
            .copied()
            .filter(|provider| *provider != "volcengine_ark")
            .collect();
        let presets: BTreeSet<&str> = kind_plan_providers
            .union(&region_only_presets)
            .copied()
            .collect();
        let region_plans: BTreeSet<(&str, &str, &str)> = routes
            .iter()
            .filter(|r| !r.region.is_empty())
            .map(|r| (r.provider_id.as_str(), r.region.as_str(), r.plan.as_str()))
            .collect();
        let region_routes = routes.iter().filter(|r| !r.region.is_empty()).count();

        let mut protocols: BTreeMap<String, usize> = BTreeMap::new();
        let mut route_origins: BTreeMap<String, usize> = BTreeMap::new();
        let mut adapter_versions: BTreeMap<String, usize> = BTreeMap::new();
        let mut supported = 0_usize;
        let mut models_unauthenticated = 0_usize;
        for route in routes {
            *protocols
                .entry(route.protocol.as_str().to_owned())
                .or_default() += 1;
            *route_origins
                .entry(route.route_origin.as_str().to_owned())
                .or_default() += 1;
            *adapter_versions
                .entry(route.adapter_version.clone())
                .or_default() += 1;
            supported += usize::from(route.supported);
            models_unauthenticated += usize::from(route.models_unauthenticated);
        }
        Self {
            routes: routes.len(),
            providers: providers.len(),
            families: families.len(),
            presets: presets.len(),
            region_plans: region_plans.len(),
            region_providers: region_providers.len(),
            region_routes,
            supported,
            special: routes.len() - supported,
            models_unauthenticated,
            protocols,
            route_origins,
            adapter_versions,
        }
    }
}

static CATALOG: OnceLock<Catalog> = OnceLock::new();

/// The compiled-in, validated catalog.
///
/// # Panics
///
/// Panics only if the checked-in `data/catalog.json` no longer parses. That is
/// a build/test defect: `tests/catalog_contract.rs` and this crate's catalog
/// tests exercise the same file before a release.
pub fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| {
        Catalog::from_json(CATALOG_JSON)
            .unwrap_or_else(|error| panic!("frozen route catalog cannot be parsed: {error}"))
    })
}

/// The compiled-in routes.
pub fn routes() -> &'static [RouteSpec] {
    catalog().routes()
}

/// Routes for one provider, from the compiled-in catalog.
pub fn provider_routes(provider_id: &str) -> Vec<&'static RouteSpec> {
    catalog().provider_routes(provider_id)
}

/// Routes for one family, from the compiled-in catalog.
pub fn routes_for_family(family: &str) -> Vec<&'static RouteSpec> {
    catalog().routes_for_family(family)
}

/// Resolve a provider id to its canonical family, preserving the Python fallback.
pub fn family_for_provider(provider_id: &str) -> String {
    canonical_family_or_self(provider_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_catalog_parses_with_expected_counts() {
        let stats = catalog().stats();
        assert_eq!(stats.routes, 322);
        assert_eq!(stats.providers, 77);
        assert_eq!(stats.families, 57);
        assert_eq!(stats.presets, 63);
        assert_eq!(stats.region_plans, 68);
        assert_eq!(stats.region_providers, 16);
        assert_eq!(stats.region_routes, 180);
        assert_eq!(stats.supported, 307);
        assert_eq!(stats.special, 15);
        assert_eq!(stats.models_unauthenticated, 9);
    }

    #[test]
    fn route_lookup_is_stable_and_family_aliases_resolve() {
        assert_eq!(provider_routes("bedrock-mantle").len(), 51);
        assert_eq!(provider_routes("missing").len(), 0);
        assert_eq!(
            routes_for_family("dashscope").len(),
            routes_for_family("qwen").len()
        );
        assert!(
            routes_for_family("dashscope")
                .iter()
                .all(|r| r.family == "qwen")
        );
        assert_eq!(family_for_provider("bedrock-mantle"), "bedrock");
    }

    #[test]
    fn duplicate_route_keys_are_rejected() {
        let json = r#"[
            {"provider_id":"p","family":"p","preset_id":"p","region":"","plan":"","protocol":"openai_chat","base_url":"https://example.test/v1/chat/completions","auth_endpoint":"","models_endpoint":"","models_unauthenticated":false,"supported":true,"route_origin":"official","adapter_version":"v2"},
            {"provider_id":"p","family":"p","preset_id":"p","region":"","plan":"","protocol":"openai_chat","base_url":"https://example.test/v1/chat/completions","auth_endpoint":"","models_endpoint":"","models_unauthenticated":false,"supported":true,"route_origin":"official","adapter_version":"v2"}
        ]"#;
        assert!(matches!(
            Catalog::from_json(json),
            Err(CatalogError::DuplicateRoute(_))
        ));
    }

    #[test]
    fn multi_field_routes_are_not_probeable() {
        let route = routes()
            .iter()
            .find(|route| route.protocol == Protocol::MultiField)
            .expect("catalog contains multi_field routes");
        assert!(route.is_multi_field());
        assert!(!route.is_probeable());
        assert!(route.base_url.is_empty());
    }
}
