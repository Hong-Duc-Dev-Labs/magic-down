use magicdown_testserver::{TestServerConfig, start_http_test_server};
use std::sync::Arc;

#[tokio::main]
async fn main() {
    let payload = vec![0xABu8; 8 * 1024 * 1024];
    let cfg = TestServerConfig {
        payload: Arc::new(payload),
        supports_range: true,
        max_concurrent_connections: None,
        slow_first_connection_delay_ms: 40,
        ..Default::default()
    };
    let (addr, _stats, _handle) = start_http_test_server(cfg).await;
    println!("magicdown-testserver listening on http://{addr}/file.bin");
    println!("Press Ctrl+C to stop.");
    let _ = tokio::signal::ctrl_c().await;
}
