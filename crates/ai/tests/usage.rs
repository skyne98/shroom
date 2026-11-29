//! `/usage` over the wire: the right path, the key as a bearer, the answer
//! parsed. An in-process server answers, so no network and no real key.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

/// Serves one request: records it, answers `body` with `status`.
async fn serve(status: u16, body: &'static str) -> (String, Arc<Mutex<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(String::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0; 4096];
        let read = socket.read(&mut buffer).await.unwrap();
        *record.lock().await = String::from_utf8_lossy(&buffer[..read]).into_owned();
        let response = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
    });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn deepseek_balance_is_read_from_user_balance() {
    let (base, seen) = serve(
        200,
        r#"{"is_available": true, "balance_infos": [{"currency": "USD", "total_balance": "12.50", "granted_balance": "2.50", "topped_up_balance": "10.00"}]}"#,
    )
    .await;
    let usage = shroom_ai::usage::fetch_at("deepseek", Some("sk-test"), Some(&base))
        .await
        .unwrap();
    assert_eq!(usage.credit.as_deref(), Some("$12.50 left (2.50 granted)"));
    let request = seen.lock().await.clone();
    assert!(request.starts_with("GET /user/balance"), "{request}");
    assert!(
        request
            .to_lowercase()
            .contains("authorization: bearer sk-test"),
        "{request}"
    );
}

#[tokio::test]
async fn openrouter_credits_are_read_from_credits() {
    let (base, seen) = serve(
        200,
        r#"{"data": {"total_credits": 20.0, "total_usage": 5.0}}"#,
    )
    .await;
    let usage = shroom_ai::usage::fetch_at("openrouter", Some("sk-or"), Some(&base))
        .await
        .unwrap();
    assert_eq!(
        usage.credit.as_deref(),
        Some("$15.00 left of $20.00 bought · $5.00 used")
    );
    assert!(seen.lock().await.starts_with("GET /credits"));
}

#[tokio::test]
async fn an_error_answer_is_the_notice() {
    let (base, _) = serve(401, r#"{"error": {"message": "invalid key"}}"#).await;
    let err = shroom_ai::usage::fetch_at("openrouter", Some("bad"), Some(&base))
        .await
        .unwrap_err();
    assert!(err.contains("401"), "{err}");
}
