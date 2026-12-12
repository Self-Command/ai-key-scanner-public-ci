//! Contract tests for the frozen validation route catalog (`data/catalog.json`).
//!
//! Frozen from `ai-key-scanner` @ `bab5024`:
//! `src/gitee_key_scan/verification/registry.py::all_provider_routes()`.
//! Provenance, counts and the one-time export procedure live in `data/README.md`.
//!
//! These tests are the machine-checkable half of that freeze: adding, removing or
//! mutating a route must fail here first, and then go through a re-export whose
//! count/definition changes are reviewed together with `data/README.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::Value;

const CATALOG: &str = include_str!("../data/catalog.json");

/// The 13 `RouteSpec` fields, in declaration order.
const FIELDS: [&str; 13] = [
    "provider_id",
    "family",
    "preset_id",
    "region",
    "plan",
    "protocol",
    "base_url",
    "auth_endpoint",
    "models_endpoint",
    "models_unauthenticated",
    "supported",
    "route_origin",
    "adapter_version",
];

const STRING_FIELDS: [&str; 11] = [
    "provider_id",
    "family",
    "preset_id",
    "region",
    "plan",
    "protocol",
    "base_url",
    "auth_endpoint",
    "models_endpoint",
    "route_origin",
    "adapter_version",
];

const BOOLEAN_FIELDS: [&str; 2] = ["models_unauthenticated", "supported"];

const PROTOCOLS: [&str; 5] = [
    "openai_chat",
    "anthropic",
    "responses",
    "decision",
    "multi_field",
];

fn routes() -> &'static [Value] {
    static ROUTES: OnceLock<Vec<Value>> = OnceLock::new();
    ROUTES.get_or_init(|| {
        let value: Value = serde_json::from_str(CATALOG).expect("catalog.json must be valid JSON");
        value
            .as_array()
            .expect("catalog.json top level must be an array of routes")
            .clone()
    })
}

fn text<'a>(route: &'a Value, field: &str) -> &'a str {
    route
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("field {field:?} must be a string: {route}"))
}

fn flag(route: &Value, field: &str) -> bool {
    route
        .get(field)
        .and_then(Value::as_bool)
        .unwrap_or_else(|| panic!("field {field:?} must be a boolean: {route}"))
}

fn provider(route: &Value) -> &str {
    text(route, "provider_id")
}

fn region(route: &Value) -> &str {
    text(route, "region")
}

/// `(region, plan)` pairs for one provider's region routes.
fn region_signature<'a>(routes: &'a [Value], provider_id: &str) -> BTreeSet<(&'a str, &'a str)> {
    routes
        .iter()
        .filter(|route| provider(route) == provider_id && !region(route).is_empty())
        .map(|route| (region(route), text(route, "plan")))
        .collect()
}

#[test]
fn catalog_is_utf8_without_bom_and_has_exactly_13_fields_per_route() {
    assert!(
        !CATALOG.starts_with('\u{feff}'),
        "catalog.json must be UTF-8 without BOM"
    );

    let expected: BTreeSet<&str> = FIELDS.into_iter().collect();
    for (index, route) in routes().iter().enumerate() {
        let object = route
            .as_object()
            .unwrap_or_else(|| panic!("route #{index} must be a JSON object: {route}"));
        assert_eq!(
            object.len(),
            FIELDS.len(),
            "route #{index} must have exactly 13 fields: {route}"
        );
        let actual: BTreeSet<&str> = object.keys().map(String::as_str).collect();
        assert_eq!(
            actual, expected,
            "route #{index} has an unexpected field set: {route}"
        );

        for field in STRING_FIELDS {
            assert!(
                object.get(field).is_some_and(Value::is_string),
                "route #{index} field {field:?} must be a string: {route}"
            );
        }
        for field in BOOLEAN_FIELDS {
            assert!(
                object.get(field).is_some_and(Value::is_boolean),
                "route #{index} field {field:?} must be a boolean: {route}"
            );
        }
    }
}

#[test]
fn frozen_totals_are_322_77_307_plus_15() {
    let routes = routes();
    assert_eq!(routes.len(), 322, "frozen route count");

    let providers: BTreeSet<&str> = routes.iter().map(provider).collect();
    assert_eq!(providers.len(), 77, "distinct provider_id count");

    let families: BTreeSet<&str> = routes.iter().map(|route| text(route, "family")).collect();
    assert_eq!(families.len(), 57, "distinct family count");

    let supported = routes
        .iter()
        .filter(|route| flag(route, "supported"))
        .count();
    assert_eq!(supported, 307, "supported route count");
    assert_eq!(
        routes.len() - supported,
        15,
        "special (unsupported) route count"
    );

    let unauthenticated = routes
        .iter()
        .filter(|route| flag(route, "models_unauthenticated"))
        .count();
    assert_eq!(
        unauthenticated, 9,
        "routes whose model listing is public (models_unauthenticated)"
    );

    // Design §5.4 calls out that the largest provider must not be truncated.
    let bedrock_mantle = routes
        .iter()
        .filter(|route| provider(route) == "bedrock-mantle")
        .count();
    assert_eq!(
        bedrock_mantle, 51,
        "bedrock-mantle must keep all 51 routes (17 regions x 3 protocols)"
    );
}

#[test]
fn protocol_distribution_matches_python_export() {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for route in routes() {
        *counts.entry(text(route, "protocol")).or_default() += 1;
    }
    assert_eq!(
        counts,
        BTreeMap::from([
            ("anthropic", 102),
            ("decision", 14),
            ("multi_field", 9),
            ("openai_chat", 133),
            ("responses", 64),
        ]),
        "protocol distribution must match the Python catalog"
    );
}

#[test]
fn route_origin_distribution_is_official_267_relay_55() {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for route in routes() {
        *counts.entry(text(route, "route_origin")).or_default() += 1;
    }
    assert_eq!(
        counts,
        BTreeMap::from([("official", 267), ("relay", 55)]),
        "route_origin distribution"
    );
}

#[test]
fn region_census_is_180_rows_68_plans_16_providers() {
    let region_routes: Vec<&Value> = routes()
        .iter()
        .filter(|route| !region(route).is_empty())
        .collect();
    assert_eq!(
        region_routes.len(),
        180,
        "region non-empty rows after protocol expansion"
    );

    let plans: BTreeSet<(&str, &str, &str)> = region_routes
        .iter()
        .map(|route| (provider(route), region(route), text(route, "plan")))
        .collect();
    assert_eq!(
        plans.len(),
        68,
        "distinct (provider_id, region, plan): the 68 region-plan entries"
    );

    let providers: BTreeSet<&str> = region_routes.iter().map(|route| provider(route)).collect();
    assert_eq!(providers.len(), 16, "providers carrying region plans");

    for route in region_routes {
        assert!(
            !text(route, "plan").is_empty(),
            "a region route must name its plan: {route}"
        );
    }
}

/// The 63 preset providers cannot be read straight off a single field: Python's
/// registry sets `preset_id = provider_id` for every route, including native specs.
/// Preset membership is therefore reconstructed by the same rule the export used:
/// a base route with a Magpie `preset_kind` (`vendor`/`relay`/`local`), or a
/// region-only preset (`bedrock`, `bedrock-mantle`, `qwencloud`). `volcengine_ark`
/// is a native alias: `validation.py` copies `volcengine`'s region specs onto it,
/// so it must not be counted as a preset.
#[test]
fn preset_census_is_63_providers() {
    let routes = routes();
    let kind_plan: BTreeSet<&str> = routes
        .iter()
        .filter(|route| matches!(text(route, "plan"), "vendor" | "relay" | "local"))
        .map(provider)
        .collect();
    assert_eq!(
        kind_plan.len(),
        60,
        "preset providers with a kind-plan base route"
    );

    let region_providers: BTreeSet<&str> = routes
        .iter()
        .filter(|route| !region(route).is_empty())
        .map(provider)
        .collect();
    let region_only: BTreeSet<&str> = region_providers
        .difference(&kind_plan)
        .copied()
        .filter(|provider| *provider != "volcengine_ark")
        .collect();
    assert_eq!(
        region_only,
        BTreeSet::from(["bedrock", "bedrock-mantle", "qwencloud"]),
        "region-only Magpie presets"
    );

    let providers: BTreeSet<&str> = routes.iter().map(provider).collect();
    let presets: BTreeSet<&str> = kind_plan.union(&region_only).copied().collect();
    assert_eq!(presets.len(), 63, "Magpie preset provider count");
    assert_eq!(
        providers.len() - presets.len(),
        14,
        "native provider specs without a Magpie preset"
    );

    // The alias exception is only valid while its region plans mirror volcengine.
    assert_eq!(
        region_signature(routes, "volcengine_ark"),
        region_signature(routes, "volcengine"),
        "volcengine_ark must only duplicate volcengine's region plans"
    );
    assert_eq!(
        region_signature(routes, "volcengine_ark").len(),
        3,
        "volcengine_ark duplicates exactly three region plans"
    );
}

#[test]
fn route_invariants_and_special_reasons_hold() {
    let mut multi_field = 0_usize;
    let mut local = 0_usize;
    let mut workspace = 0_usize;

    for route in routes() {
        let provider_id = provider(route);
        let protocol = text(route, "protocol");
        let base_url = text(route, "base_url");
        let supported = flag(route, "supported");
        let models_unauthenticated = flag(route, "models_unauthenticated");

        assert!(!provider_id.is_empty(), "provider_id must not be empty");
        assert!(
            !text(route, "family").is_empty(),
            "family must not be empty: {route}"
        );
        assert_eq!(
            text(route, "preset_id"),
            provider_id,
            "Python registry sets preset_id = provider_id: {route}"
        );
        assert!(
            PROTOCOLS.contains(&protocol),
            "unknown protocol {protocol:?}: {route}"
        );
        assert!(
            matches!(text(route, "route_origin"), "official" | "relay"),
            "catalog route_origin is official or relay: {route}"
        );
        assert_eq!(
            text(route, "adapter_version"),
            "v2",
            "all frozen routes use adapter v2: {route}"
        );

        if protocol == "multi_field" {
            assert!(
                base_url.is_empty(),
                "multi_field has no keyed endpoint: {route}"
            );
            assert!(!supported, "multi_field is always special: {route}");
        } else {
            assert!(
                !base_url.is_empty(),
                "a keyed protocol must have a base_url: {route}"
            );
        }

        assert!(
            !text(route, "models_endpoint").is_empty() || protocol == "multi_field",
            "only multi_field may omit models_endpoint: {route}"
        );
        assert!(
            !text(route, "auth_endpoint").is_empty()
                || protocol == "multi_field"
                || models_unauthenticated,
            "auth_endpoint may only be omitted for multi_field or public model listings: {route}"
        );

        if supported {
            assert!(
                !text(route, "models_endpoint").is_empty(),
                "a supported route needs a models_endpoint: {route}"
            );
        } else if protocol == "multi_field" {
            multi_field += 1;
        } else if text(route, "plan") == "local" {
            local += 1;
        } else if base_url.contains("{WorkspaceId}") {
            workspace += 1;
        } else {
            panic!("special route without a recorded reason: {route}");
        }

        if !region(route).is_empty() {
            assert!(
                !text(route, "plan").is_empty(),
                "a region route must name its plan: {route}"
            );
        }
    }

    assert_eq!((multi_field, local, workspace), (9, 4, 2));
    assert_eq!(
        multi_field + local + workspace,
        15,
        "the 15 special routes are partitioned by reason"
    );
}

#[test]
fn empty_field_census_matches_the_reviewed_contract() {
    let routes = routes();
    let count_empty = |field: &str| {
        routes
            .iter()
            .filter(|route| text(route, field).is_empty())
            .count()
    };

    assert_eq!(count_empty("region"), 142, "routes without a region");
    assert_eq!(count_empty("plan"), 14, "native routes without a plan");
    assert_eq!(
        count_empty("base_url"),
        9,
        "multi_field routes without a base_url"
    );
    assert_eq!(
        count_empty("auth_endpoint"),
        9,
        "multi_field routes plus public model-listing routes"
    );
    assert_eq!(
        count_empty("models_endpoint"),
        3,
        "multi_field routes without a models endpoint"
    );
}

#[test]
fn route_dedup_key_is_unique_and_matches_python_registry() {
    let routes = routes();
    let keys: BTreeSet<(&str, &str, &str, &str, &str)> = routes
        .iter()
        .map(|route| {
            (
                provider(route),
                region(route),
                text(route, "plan"),
                text(route, "protocol"),
                text(route, "base_url"),
            )
        })
        .collect();
    assert_eq!(
        keys.len(),
        routes.len(),
        "route dedup key (provider_id, region, plan, protocol, base_url) must be unique"
    );
    assert_eq!(keys.len(), 322);
}
