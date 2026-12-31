//! DNS rebinding 対策。ブラウザが別の名前で 127.0.0.1 へ繋いできたら拒否する
use noth_fakecord::router;
use noth_fakecord::state::{AppState, World};
use reqwest::StatusCode;
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn start_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = router::build(AppState::new(World::seed()));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

async fn status(port: u16, path: &str, host: &str) -> StatusCode {
    reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}{path}"))
        .header("Host", host)
        .header("Authorization", "Bot token")
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn only_loopback_hosts_are_accepted() {
    let port = start_server().await;
    for path in ["/_fake/status", "/api/v10/users/@me"] {
        for host in ["127.0.0.1", "127.0.0.1:1", "localhost", "LocalHost:3900"] {
            assert_eq!(status(port, path, host).await, StatusCode::OK, "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:3900",
            "127.0.0.1.evil.example",
            "localhost.evil.example:3900",
            "",
        ] {
            assert_eq!(
                status(port, path, host).await,
                StatusCode::FORBIDDEN,
                "{host}"
            );
        }
    }
}

#[tokio::test]
async fn gateway_also_checks_the_host() {
    let port = start_server().await;
    let request = |host: &str| {
        let mut r = format!("ws://127.0.0.1:{port}/ws")
            .into_client_request()
            .unwrap();
        r.headers_mut().insert("Host", host.parse().unwrap());
        r
    };
    assert!(connect_async(request("localhost:3900")).await.is_ok());
    assert!(connect_async(request("evil.example")).await.is_err());
}
