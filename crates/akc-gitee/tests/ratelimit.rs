//! Global QPS pacer tests. Small intervals keep the suite fast while still
//! proving that concurrent acquires are spaced by the configured rate.

use std::time::{Duration, Instant};

use akc_gitee::{GiteeClient, GiteeConfig};

fn client_with_qps(qps: f64) -> GiteeClient {
    GiteeClient::new(GiteeConfig {
        qps,
        ..GiteeConfig::default()
    })
    .expect("client builds")
}

#[tokio::test]
async fn qps_limiter_paces_concurrent_acquires() {
    let client = client_with_qps(50.0);
    let start = Instant::now();
    let (first, second, third) = tokio::join!(client.acquire(), client.acquire(), client.acquire());
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(25),
        "three acquires at 50 qps must take at least two 20 ms intervals, took {elapsed:?}"
    );
    assert_eq!(first, Duration::ZERO);
    assert!(!second.is_zero());
    assert!(!third.is_zero());

    let metrics = client.metrics();
    assert_eq!(metrics.waits, 2);
    assert!(
        metrics.waited >= Duration::from_millis(30),
        "recorded waits should approach 60 ms, got {:?}",
        metrics.waited
    );
    assert_eq!(metrics.requests, 0, "acquire is not an HTTP request");
}

#[tokio::test]
async fn zero_qps_disables_pacing() {
    let client = client_with_qps(0.0);
    tokio::join!(client.acquire(), client.acquire(), client.acquire());
    let metrics = client.metrics();
    assert_eq!(metrics.waits, 0);
    assert_eq!(metrics.waited, Duration::ZERO);
}

#[tokio::test]
async fn sequential_acquires_are_spaced_by_the_interval() {
    let client = client_with_qps(100.0);
    let _ = client.acquire().await;
    let waited = client.acquire().await;
    assert!(
        waited >= Duration::from_millis(9),
        "second acquire should wait about 10 ms, waited {waited:?}"
    );
    assert!(client.metrics().waited >= Duration::from_millis(9));
}
