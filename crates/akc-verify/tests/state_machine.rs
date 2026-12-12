//! HTTP classification truth table and the three-axis public projection.
//!
//! These tests encode the "do not convict without evidence" contract:
//! network failures, 429, 5xx, quota failures, ambiguous 403 and unprobed
//! routes must never become `INVALID`.

use akc_verify::state::{
    AuthStatus, CapabilityStatus, ProbeOutcome, ProbeSemantic, ProviderSemantics, PublicStatus,
    QuotaStatus, RouteAggregate, RouteEvidence, aggregate_route_evidence,
    classify_all_probe_failures, classify_http_status, classify_http_status_default, project,
    public_status_for, verdict_channel_label, verdict_proven,
};

fn outcome(code: u16) -> ProbeOutcome {
    ProbeOutcome::new(code)
}

fn semantics(code: u16, semantic: ProbeSemantic) -> ProviderSemantics {
    let mut map = ProviderSemantics::new();
    map.insert(code, semantic);
    map
}

#[test]
fn http_status_truth_table() {
    let unchecked = (AuthStatus::Unchecked, CapabilityStatus::Unproven);
    assert_eq!(classify_http_status_default(&outcome(0)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(402)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(429)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(500)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(503)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(403)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(400)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(404)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(405)), unchecked);
    assert_eq!(classify_http_status_default(&outcome(422)), unchecked);
    assert_eq!(
        classify_http_status_default(&outcome(401)),
        (AuthStatus::Invalid, CapabilityStatus::Unproven)
    );

    let success = ProbeOutcome {
        response_ok: true,
        ..outcome(200)
    };
    assert_eq!(
        classify_http_status_default(&success),
        (AuthStatus::Valid, CapabilityStatus::Ok)
    );

    let public_listing = ProbeOutcome {
        response_ok: true,
        models_endpoint: true,
        models_unauthenticated: true,
        ..outcome(200)
    };
    assert_eq!(classify_http_status_default(&public_listing), unchecked);

    let unauthenticated = ProbeOutcome {
        response_ok: true,
        auth_protected: false,
        ..outcome(200)
    };
    assert_eq!(classify_http_status_default(&unauthenticated), unchecked);
}

#[test]
fn provider_semantics_for_403_and_400_family() {
    assert_eq!(
        classify_http_status(&outcome(403), &semantics(403, ProbeSemantic::Invalid)),
        (AuthStatus::Forbidden, CapabilityStatus::Unproven)
    );
    assert_eq!(
        classify_http_status(&outcome(403), &semantics(403, ProbeSemantic::Restricted)),
        (AuthStatus::Valid, CapabilityStatus::Restricted)
    );

    let auth_evidence = ProbeOutcome {
        auth_evidence: true,
        ..outcome(404)
    };
    assert_eq!(
        classify_http_status_default(&auth_evidence),
        (AuthStatus::Valid, CapabilityStatus::Restricted)
    );

    for code in [400_u16, 404, 405, 422] {
        assert_eq!(
            classify_http_status(&outcome(code), &semantics(code, ProbeSemantic::Invalid)),
            (AuthStatus::Invalid, CapabilityStatus::Unproven)
        );
        assert_eq!(
            classify_http_status(&outcome(code), &semantics(code, ProbeSemantic::Restricted)),
            (AuthStatus::Valid, CapabilityStatus::Restricted)
        );
    }

    assert_eq!(
        classify_http_status(&outcome(418), &semantics(418, ProbeSemantic::Valid)),
        (AuthStatus::Valid, CapabilityStatus::Ok)
    );
    assert_eq!(
        classify_http_status(&outcome(418), &semantics(418, ProbeSemantic::Invalid)),
        (AuthStatus::Invalid, CapabilityStatus::Unproven)
    );
    assert_eq!(
        classify_http_status_default(&outcome(418)),
        (AuthStatus::Unchecked, CapabilityStatus::Unproven)
    );
}

#[test]
fn quota_success_can_prove_auth_and_account_only_is_not_applicable() {
    let quota_success = ProbeOutcome {
        quota_endpoint: true,
        quota_schema_ok: true,
        ..outcome(200)
    };
    assert_eq!(
        classify_http_status_default(&quota_success),
        (AuthStatus::Valid, CapabilityStatus::Ok)
    );

    let account_only = ProbeOutcome {
        account_only: true,
        ..quota_success.clone()
    };
    assert_eq!(
        classify_http_status_default(&account_only),
        (AuthStatus::Valid, CapabilityStatus::NotApplicable)
    );

    let public_quota = ProbeOutcome {
        auth_protected: false,
        ..quota_success
    };
    assert_eq!(
        classify_http_status_default(&public_quota),
        (AuthStatus::Unchecked, CapabilityStatus::Unproven)
    );

    let evidence = classify_all_probe_failures(&[account_only], false);
    assert_eq!(evidence.auth_status, AuthStatus::Valid);
    assert_eq!(evidence.capability_status, CapabilityStatus::NotApplicable);
    assert_eq!(evidence.quota_status, QuotaStatus::Has);
    assert!(evidence.account_only);
}

#[test]
fn public_status_projection_is_exhaustive() {
    assert_eq!(
        public_status_for(
            AuthStatus::Invalid,
            CapabilityStatus::Unproven,
            QuotaStatus::NotApplicable
        ),
        PublicStatus::Invalid
    );
    assert_eq!(
        public_status_for(
            AuthStatus::Forbidden,
            CapabilityStatus::Unproven,
            QuotaStatus::NotApplicable
        ),
        PublicStatus::Invalid
    );
    assert_eq!(
        public_status_for(
            AuthStatus::Unchecked,
            CapabilityStatus::Unproven,
            QuotaStatus::NotApplicable
        ),
        PublicStatus::Pending
    );
    assert_eq!(
        public_status_for(
            AuthStatus::Valid,
            CapabilityStatus::Unproven,
            QuotaStatus::NotApplicable
        ),
        PublicStatus::Pending
    );
    assert_eq!(
        public_status_for(
            AuthStatus::Valid,
            CapabilityStatus::NotApplicable,
            QuotaStatus::Has
        ),
        PublicStatus::Valid
    );
    assert_eq!(
        public_status_for(
            AuthStatus::Valid,
            CapabilityStatus::Unproven,
            QuotaStatus::Has
        ),
        PublicStatus::Valid
    );
    assert_eq!(
        public_status_for(
            AuthStatus::Valid,
            CapabilityStatus::Restricted,
            QuotaStatus::NotApplicable
        ),
        PublicStatus::Valid
    );
    assert_eq!(
        public_status_for(AuthStatus::Valid, CapabilityStatus::Ok, QuotaStatus::Zero),
        PublicStatus::ValidNoQuota
    );
    assert_eq!(
        public_status_for(
            AuthStatus::Valid,
            CapabilityStatus::Ok,
            QuotaStatus::Exhausted
        ),
        PublicStatus::ValidNoQuota
    );
}

#[test]
fn fake_and_checking_precede_probe_axes() {
    assert_eq!(
        project(
            "PLACEHOLDER",
            false,
            AuthStatus::Valid,
            CapabilityStatus::Ok,
            QuotaStatus::Has
        ),
        PublicStatus::Fake
    );
    assert_eq!(
        project(
            "candidate",
            true,
            AuthStatus::Unchecked,
            CapabilityStatus::Unproven,
            QuotaStatus::NotApplicable
        ),
        PublicStatus::Checking
    );
}

#[test]
fn forty_two_is_not_valid_no_quota_without_authentication() {
    let evidence = classify_all_probe_failures(&[outcome(402)], false);
    assert_eq!(evidence.auth_status, AuthStatus::Unchecked);
    assert!(evidence.quota_exhausted);
    assert_eq!(evidence.quota_status, QuotaStatus::Exhausted);
    assert_eq!(
        public_status_for(
            evidence.auth_status,
            evidence.capability_status,
            evidence.quota_status
        ),
        PublicStatus::Pending
    );
    assert_eq!(
        aggregate_route_evidence(&[evidence]),
        RouteAggregate::Pending
    );

    let mut proved = RouteEvidence::new("p");
    proved.checked = true;
    proved.auth_status = AuthStatus::Valid;
    proved.capability_status = CapabilityStatus::Ok;
    proved.quota_status = QuotaStatus::Exhausted;
    assert_eq!(
        aggregate_route_evidence(&[proved]),
        RouteAggregate::ValidNoQuota
    );
}

#[test]
fn ambiguous_403_and_429_are_pending_not_invalid() {
    for code in [403_u16, 429] {
        let (auth, capability) = classify_http_status_default(&outcome(code));
        let evidence = RouteEvidence {
            provider: "p".to_owned(),
            auth_status: auth,
            capability_status: capability,
            checked: true,
            attempts: vec![outcome(code)],
            ..RouteEvidence::default()
        };
        assert_eq!(
            aggregate_route_evidence(&[evidence]),
            RouteAggregate::Pending,
            "HTTP {code} must not convict"
        );
    }
}

#[test]
fn restricted_403_aggregates_to_valid() {
    let evidence = RouteEvidence {
        provider: "p".to_owned(),
        auth_status: AuthStatus::Valid,
        capability_status: CapabilityStatus::Restricted,
        checked: true,
        attempts: vec![outcome(403)],
        ..RouteEvidence::default()
    };
    assert_eq!(aggregate_route_evidence(&[evidence]), RouteAggregate::Valid);
}

#[test]
fn unprobed_routes_never_turn_a_rejection_into_invalid() {
    let mut rejected = RouteEvidence::new("p");
    rejected.checked = true;
    rejected.auth_status = AuthStatus::Invalid;
    rejected.attempts = vec![outcome(401)];

    let mut unprobed = RouteEvidence::new("p");
    unprobed.checked = false;
    unprobed.unprobed_routes = 1;

    assert_eq!(
        aggregate_route_evidence(&[rejected.clone(), unprobed]),
        RouteAggregate::Pending
    );
    assert_eq!(
        aggregate_route_evidence(&[rejected]),
        RouteAggregate::Invalid
    );

    let mut unprobed_only = RouteEvidence::new("p");
    unprobed_only.unprobed_routes = 51;
    assert_eq!(
        aggregate_route_evidence(&[unprobed_only]),
        RouteAggregate::Pending
    );

    let unsupported = RouteEvidence {
        route_supported: false,
        ..RouteEvidence::default()
    };
    assert_eq!(
        aggregate_route_evidence(&[unsupported]),
        RouteAggregate::MultiFieldRequired
    );
}

#[test]
fn verdict_labels_match_the_baseline() {
    assert_eq!(verdict_channel_label("models"), "模型接口");
    assert_eq!(verdict_channel_label("manual_models"), "模型接口");
    assert_eq!(verdict_channel_label("minimal_request"), "模型接口");
    assert_eq!(verdict_channel_label("quota"), "额度接口");
    assert_eq!(verdict_channel_label("manual_quota"), "额度接口");
    assert_eq!(verdict_channel_label("account_probe"), "额度接口");
    assert_eq!(verdict_channel_label("none"), "未探测");
    assert_eq!(verdict_channel_label(""), "未探测");
    assert_eq!(verdict_channel_label("custom_probe"), "custom_probe");

    assert!(verdict_proven("models", 401));
    assert!(!verdict_proven("models", 0));
    assert!(!verdict_proven("quota", 200));
}
