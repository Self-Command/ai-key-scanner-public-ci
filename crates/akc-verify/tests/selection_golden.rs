//! Route-selection golden tests. Expected counts were checked against
//! `validation.py::_candidate_specs` at `bab5024` for every case where the
//! frozen catalog carries the relevant spec; runtime aliases are recreated in
//! `select::runtime_specs`.

use std::collections::BTreeSet;

use akc_verify::catalog::{Protocol, provider_routes, routes_for_family};
use akc_verify::select::{SelectionStatus, select_routes};

fn regions(selection: &akc_verify::select::Selection) -> BTreeSet<&str> {
    selection
        .routes
        .iter()
        .map(|route| route.route.region.as_str())
        .collect()
}

#[test]
fn bedrock_mantle_is_not_truncated_and_host_context_selects_one_region() {
    let all = select_routes("bedrock-mantle", "", "");
    assert_eq!(all.status, SelectionStatus::Ok);
    assert_eq!(all.routes.len(), 51);
    assert_eq!(all.probeable_count(), 51);
    assert!(
        all.routes.len() > 32,
        "selection has no fixed request budget"
    );

    let host = select_routes(
        "bedrock-mantle",
        "",
        "https://bedrock-mantle.ap-southeast-1.api.aws/v1/models",
    );
    assert_eq!(host.routes.len(), 3);
    assert_eq!(regions(&host), BTreeSet::from(["ap-southeast-1"]));

    // A bare AWS region token is neither a hostname nor a CN/INTL region class.
    let token = select_routes("bedrock-mantle", "", "ap-southeast-1");
    assert_eq!(token.routes.len(), 51);
}

#[test]
fn host_context_selects_the_matching_spec_group() {
    let zhipu = select_routes(
        "zhipu",
        "",
        "https://open.bigmodel.cn/api/paas/v4/chat/completions",
    );
    assert_eq!(zhipu.status, SelectionStatus::Ok);
    assert_eq!(regions(&zhipu), BTreeSet::from(["api"]));
    assert!(
        zhipu
            .routes
            .iter()
            .all(|route| route.route.provider_id == "zhipu")
    );

    let moonshot_ai = select_routes("moonshot", "", "https://api.moonshot.ai/v1/models");
    assert_eq!(moonshot_ai.routes.len(), 2);
    assert!(
        moonshot_ai
            .routes
            .iter()
            .all(|route| route.route.base_url.contains("moonshot.ai"))
    );

    let moonshot_cn = select_routes("moonshot", "", "https://api.moonshot.cn/v1/models");
    // The base spec has CNY and USD quota sources; both variants are retained.
    assert_eq!(moonshot_cn.routes.len(), 4);
    assert!(
        moonshot_cn
            .routes
            .iter()
            .all(|route| !route.route.base_url.contains("kimi"))
    );
}

#[test]
fn region_marker_selects_the_continental_group_and_runtime_aliases_exist() {
    let intl = select_routes("siliconflow", "", "dashscope-intl.aliyuncs.com");
    assert!(!intl.routes.is_empty());
    assert!(intl.routes.iter().all(|route| route.route.region == "intl"));

    let cn = select_routes("siliconflow", "", "open.bigmodel.cn");
    assert!(!cn.routes.is_empty());
    assert!(
        cn.routes
            .iter()
            .all(|route| route.route.region == "cn" || route.route.region.is_empty())
    );

    let dashscope_intl = select_routes(
        "dashscope",
        "",
        "https://dashscope-intl.aliyuncs.com/api/v1/models",
    );
    assert_eq!(dashscope_intl.routes.len(), 1);
    assert!(
        dashscope_intl.routes[0]
            .route
            .base_url
            .contains("dashscope-intl")
    );

    let minimax_intl = select_routes("minimax", "", "https://api.minimax.io/v1/models");
    assert_eq!(minimax_intl.routes.len(), 2);
    assert!(
        minimax_intl
            .routes
            .iter()
            .all(|route| route.route.base_url.contains("minimax.io"))
    );
}

#[test]
fn selection_never_uses_family_fallback_even_when_family_routes_exist() {
    // `zai` belongs to the `zhipu` family, but a zhipu credential must not be
    // probed against z.ai routes unless the context selected a runtime alias.
    assert!(
        routes_for_family("zhipu")
            .iter()
            .any(|route| route.provider_id == "zai")
    );
    let selection = select_routes("zhipu", "", "");
    assert!(!selection.routes.is_empty());
    assert!(
        selection
            .routes
            .iter()
            .all(|route| route.route.provider_id == "zhipu")
    );
}

#[test]
fn multi_field_and_unsupported_providers_have_explicit_statuses() {
    let huggingface = select_routes("huggingface", "", "");
    assert_eq!(huggingface.status, SelectionStatus::IncompleteCredential);
    assert_eq!(huggingface.routes.len(), 1);
    assert_eq!(huggingface.routes[0].route.protocol, Protocol::MultiField);
    assert_eq!(huggingface.probeable_count(), 0);
    assert!(huggingface.incomplete_credential());

    let google = select_routes("google_ai", "", "");
    assert_eq!(google.status, SelectionStatus::IncompleteCredential);

    let ollama = select_routes("ollama", "", "");
    assert_eq!(ollama.status, SelectionStatus::Unsupported);
    assert_eq!(ollama.routes.len(), 3);
    assert!(ollama.routes.iter().all(|route| !route.route.supported));

    let unknown = select_routes("not-a-provider", "", "");
    assert_eq!(unknown.status, SelectionStatus::UnknownProvider);
    assert!(unknown.unknown_provider());
}

#[test]
fn quota_sources_are_attached_per_selected_route() {
    let deepseek = select_routes("deepseek", "", "");
    assert!(!deepseek.routes.is_empty());
    assert!(
        deepseek
            .routes
            .iter()
            .all(|route| { route.quota_url() == "https://api.deepseek.com/user/balance" })
    );

    let siliconflow = select_routes("siliconflow", "", "");
    assert!(siliconflow.routes.iter().all(|route| {
        let expected = if route.route.base_url.contains("siliconflow.com") {
            "https://api.siliconflow.com/v1/user/info"
        } else {
            "https://api.siliconflow.cn/v1/user/info"
        };
        route.quota_url() == expected
    }));

    // A relay with no host-specific quota surface falls back to the two usage
    // probes from `_quota_sources_for`.
    let selection = select_routes("bedrock-mantle", "", "");
    assert!(
        selection
            .routes
            .iter()
            .all(|route| route.quota_url().is_empty())
    );

    let openai = select_routes("openai", "sk-admin-123", "");
    assert_eq!(openai.routes.len(), 3);
    assert!(openai.routes.iter().any(|route| {
        route.route.protocol == Protocol::MultiField
            && route
                .route
                .models_endpoint
                .contains("organization/projects")
    }));
    assert!(provider_routes("openai").len() == 2);
}
