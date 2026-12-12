//! Contract check: `fixtures/api/openapi.json` operations vs the panel router.
//!
//! The router is built by `.route(...)` chains in `crates/akc-panel/src/app.rs`.
//! axum intentionally does not expose its route table, so this test statically
//! parses `build_router`'s literal route paths and method constructors.  That is
//! the same source of truth the router compiles from; a refactor that stops
//! using literal `.route("…")` calls fails loudly instead of silently skipping.
//!
//! The OpenAPI 3.1 document stays frozen at 44 operations / 38 paths. The
//! router may add backward-compatible operations after that freeze; the test
//! requires every frozen operation to remain and reports any new operations.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Method keys that count as operations in the OpenAPI `paths` object.
const HTTP_METHODS: [&str; 7] = ["get", "post", "put", "delete", "patch", "head", "options"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate lives in <root>/crates/akc-panel")
        .to_path_buf()
}

#[test]
fn openapi_operations_match_the_panel_router() {
    let openapi_path = workspace_root()
        .join("fixtures")
        .join("api")
        .join("openapi.json");
    let openapi_text = fs::read_to_string(&openapi_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", openapi_path.display()));
    let openapi: Value =
        serde_json::from_str(&openapi_text).expect("fixtures/api/openapi.json is valid JSON");

    let app_path = workspace_root()
        .join("crates")
        .join("akc-panel")
        .join("src")
        .join("app.rs");
    let app = fs::read_to_string(&app_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", app_path.display()));

    let expected = openapi_operations(&openapi);
    let actual = router_operations(&app);

    let openapi_paths = openapi["paths"]
        .as_object()
        .expect("openapi.json has a paths object")
        .len();
    let expected_paths: BTreeSet<&str> = expected
        .iter()
        .map(|operation| operation.split_once(' ').expect("operation shape").1)
        .collect();
    let actual_paths: BTreeSet<&str> = actual
        .iter()
        .map(|operation| operation.split_once(' ').expect("operation shape").1)
        .collect();

    assert_eq!(
        openapi_paths, 38,
        "fixtures/api/openapi.json must freeze 38 paths"
    );
    assert_eq!(
        expected.len(),
        44,
        "fixtures/api/openapi.json must freeze 44 operations"
    );
    assert_eq!(
        expected_paths.len(),
        38,
        "openapi operations must collapse to 38 paths"
    );
    assert_eq!(
        actual.len(),
        45,
        "build_router must register the 44 frozen operations plus the repository snapshot"
    );
    assert_eq!(
        actual_paths.len(),
        39,
        "build_router must register 39 distinct paths"
    );

    let missing: Vec<&String> = expected.difference(&actual).collect();
    let extra: Vec<&String> = actual.difference(&expected).collect();
    assert!(
        missing.is_empty(),
        "panel router is missing frozen OpenAPI operations:\n\
         missing from router ({}): {}\n\
         extra in router ({}): {}",
        missing.len(),
        join(&missing),
        extra.len(),
        join(&extra)
    );
    assert_eq!(
        extra.len(),
        1,
        "only the additive run-repository snapshot is allowed beyond OpenAPI: {}",
        join(&extra)
    );
    assert_eq!(
        extra[0].as_str(),
        "GET /api/runs/{run_id}/repositories",
        "the sole additive operation must be the run-repository snapshot"
    );
}

/// `METHOD /api/path` operations declared by the OpenAPI document.
fn openapi_operations(document: &Value) -> BTreeSet<String> {
    let paths = document["paths"]
        .as_object()
        .expect("openapi.json has a paths object");
    let mut operations = BTreeSet::new();
    for (path, item) in paths {
        let item = item
            .as_object()
            .unwrap_or_else(|| panic!("openapi path {path} is not an object"));
        for method in HTTP_METHODS {
            if item.contains_key(method) {
                operations.insert(format!("{} {}", method.to_uppercase(), path));
            }
        }
    }
    operations
}

/// Parse the literal `.route("…", get(…)…)` chain inside `build_router`.
fn router_operations(source: &str) -> BTreeSet<String> {
    let start = source
        .find("pub fn build_router")
        .expect("app.rs defines build_router");
    let nest = source[start..]
        .find(".nest(\"/api\", api)")
        .map(|offset| start + offset)
        .expect("build_router nests the api router under /api");
    let body = &source[start..nest];

    let mut operations = BTreeSet::new();
    let mut search_from = 0;
    while let Some(offset) = body[search_from..].find(".route(") {
        let after_call = search_from + offset + ".route(".len();
        let rest = &body[after_call..];
        let trimmed = rest.trim_start();
        let preview: String = trimmed.chars().take(60).collect();
        assert!(
            trimmed.starts_with('"'),
            "build_router.route() must use a literal path; found: {preview}"
        );
        let leading = rest.len() - trimmed.len();
        let path_start = after_call + leading + 1;
        let path_end = body[path_start..]
            .find('"')
            .map(|offset| path_start + offset)
            .expect("route path has a closing quote");
        let path = &body[path_start..path_end];
        assert!(
            path.starts_with('/'),
            "route path must start with `/`: {path}"
        );

        let next_route = body[path_end..]
            .find(".route(")
            .map(|offset| path_end + offset)
            .unwrap_or(body.len());
        let segment = &body[path_end..next_route];

        let mut methods = Vec::new();
        for method in HTTP_METHODS {
            if segment.contains(&format!("{method}(")) {
                methods.push(method);
            }
        }
        assert!(
            !methods.is_empty(),
            "no HTTP method constructor found for route {path}"
        );
        for method in methods {
            let operation = format!("{} /api{}", method.to_uppercase(), path);
            assert!(
                operations.insert(operation.clone()),
                "duplicate route registration: {operation}"
            );
        }
        search_from = next_route;
    }
    operations
}

fn join(items: &[&String]) -> String {
    if items.is_empty() {
        return "none".to_owned();
    }
    items
        .iter()
        .map(|item| format!("  {item}"))
        .collect::<Vec<_>>()
        .join("\n")
}
