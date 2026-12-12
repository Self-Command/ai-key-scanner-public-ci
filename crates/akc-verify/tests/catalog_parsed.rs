//! Parsed-catalog contract: the same frozen totals as `catalog_contract.rs`,
//! exercised through the typed API rather than raw JSON.

use akc_verify::catalog::{
    Protocol, RouteOrigin, catalog, family_for_provider, provider_routes, routes_for_family,
};

#[test]
fn typed_catalog_matches_the_frozen_census() {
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

    assert_eq!(
        stats.protocols,
        [
            ("anthropic".to_owned(), 102),
            ("decision".to_owned(), 14),
            ("multi_field".to_owned(), 9),
            ("openai_chat".to_owned(), 133),
            ("responses".to_owned(), 64),
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        stats.route_origins,
        [("official".to_owned(), 267), ("relay".to_owned(), 55),]
            .into_iter()
            .collect()
    );
    assert_eq!(
        stats.adapter_versions,
        [("v2".to_owned(), 322)].into_iter().collect()
    );
}

#[test]
fn provider_and_family_indexes_match_python_registry_rules() {
    assert_eq!(provider_routes("bedrock-mantle").len(), 51);
    assert_eq!(provider_routes("openai").len(), 2);
    assert_eq!(provider_routes("not-a-provider").len(), 0);

    let qwen = routes_for_family("dashscope");
    assert!(!qwen.is_empty());
    assert_eq!(qwen, routes_for_family("qwen"));
    assert!(qwen.iter().all(|route| route.family == "qwen"));

    let bedrock = routes_for_family("bedrock");
    assert!(
        bedrock
            .iter()
            .any(|route| route.provider_id == "bedrock-mantle")
    );
    assert_eq!(family_for_provider("bedrock-mantle"), "bedrock");

    // Catalog routes are verbatim: no URL normalisation, no trailing-slash work.
    let placeholder = provider_routes("bailian-decision")
        .into_iter()
        .find(|route| route.base_url.contains("{WorkspaceId}"))
        .expect("the frozen placeholder route survives parsing");
    assert!(placeholder.base_url.contains("{WorkspaceId}"));
    assert!(!placeholder.supported);
    assert_eq!(placeholder.route_origin, RouteOrigin::Official);
}

#[test]
fn multi_field_routes_are_exactly_the_nine_unsupported_providers() {
    let multi: Vec<_> = catalog()
        .routes()
        .iter()
        .filter(|route| route.protocol == Protocol::MultiField)
        .collect();
    assert_eq!(multi.len(), 9);
    assert!(multi.iter().all(|route| route.base_url.is_empty()));
    assert!(multi.iter().all(|route| !route.supported));
    assert!(multi.iter().all(|route| !route.is_probeable()));
}
