use std::path::PathBuf;

use akc_cli::args::{Cli, Command};
use akc_cli::pipeline::{PipelineConfig, load_keyword_engine_config};
use akc_core::RunParams;
use clap::Parser;

fn config_with(path: PathBuf, queries: Vec<&str>) -> PipelineConfig {
    let params = RunParams {
        keyword_config_path: path.display().to_string(),
        queries: queries.into_iter().map(str::to_owned).collect(),
        ..RunParams::default()
    };
    PipelineConfig::from_run_params(params).expect("pipeline config")
}

#[test]
fn panel_keyword_config_file_reaches_the_keyword_engine() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("keyword-config.json");
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "batch_size": 11,
            "explore_ratio": 0.45,
            "cooldown_rounds": 7,
            "replenish_rounds": 33,
            "replenish_batch": 9,
            "context_mining": true,
            "window_widening": true,
            "widen_step_days": 21,
            "max_since_days": 500,
            "extra_seed_queries": ["panel query"],
            "extra_suffixes": [" custom"],
            "disabled_queries": ["noisy"]
        }))
        .expect("json"),
    )
    .expect("write config");

    let config = config_with(path, vec!["cli override"]);
    let engine = load_keyword_engine_config(&config).expect("keyword engine config");

    assert_eq!(
        engine.packs.custom,
        vec!["cli override".to_owned(), "panel query".to_owned()]
    );
    assert_eq!(engine.packs.suffixes, vec![" custom".to_owned()]);
    assert_eq!(engine.disabled_queries, vec!["noisy".to_owned()]);
    assert_eq!(engine.batch_size, 11);
    assert!((engine.explore_ratio - 0.45).abs() < f64::EPSILON);
    assert_eq!(engine.cooldown_rounds, 7);
    assert_eq!(engine.replenish_rounds, 33);
    assert_eq!(engine.replenish_batch, 9);
    assert!(engine.context_mining);
    assert!(engine.window_widening);
    assert_eq!(engine.widen_step_days, 21);
    assert_eq!(engine.max_since_days, 500);
}

#[test]
fn cli_auto_mode_keeps_range_and_filter_settings_out_of_keyword_only() {
    let cli = Cli::try_parse_from([
        "gitee-key-scan",
        "pipeline",
        "--discovery-mode",
        "auto",
        "--query",
        "custom query",
        "--range-top-id",
        "12345",
        "--range-bottom-id",
        "12000",
        "--range-id-batch",
        "50",
        "--range-id-workers",
        "3",
        "--range-direction",
        "asc",
        "--max-stars",
        "77",
    ])
    .expect("cli parses");
    let Command::Pipeline(args) = cli.command else {
        panic!("expected pipeline");
    };
    let params = args.to_run_params();
    assert!(!params.keyword_only);
    assert_eq!(params.discovery_mode, "auto");
    assert_eq!(params.queries, vec!["custom query".to_owned()]);
    assert_eq!(params.range_top_id, 12345);
    assert_eq!(params.range_bottom_id, 12000);
    assert_eq!(params.range_id_batch, 50);
    assert_eq!(params.range_id_workers, 3);
    assert_eq!(params.range_direction, "asc");
    assert_eq!(params.max_stars, 77);
}
