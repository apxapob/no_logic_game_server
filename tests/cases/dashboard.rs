use super::*;
use futures_util::StreamExt;
use serde_json::Value;
use tokio_tungstenite::connect_async;

#[tokio::test]
async fn dashboard_is_opt_in() -> Result<()> {
    for path in ["", "  "] {
        let mut server = Relay::start(json!({"diagnosticsHtmlPath":path})).await?;
        assert!(
            Client::raw(&format!("{}diagnostics", server.url), None)
                .await
                .is_err()
        );
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn dashboard_observer_is_separate_from_players_and_receives_updates() -> Result<()> {
    let dir = Temp::new();
    let file = dir.0.join("report").join("dashboard.html");
    let options =
        json!({"diagnosticsHtmlPath":file,"diagnosticsWsUrl":"wss://monitor.example/diagnostics"});
    let mut server = Relay::start(options).await?;
    let url = format!("{}diagnostics", server.url);
    assert!(
        Client::raw(&url, Some("https://unknown.example"))
            .await
            .is_err()
    );
    let (mut viewer, _) = connect_async(url).await?;
    let first: Value = serde_json::from_str(
        tokio::time::timeout(WAIT, viewer.next())
            .await?
            .unwrap()?
            .to_text()?,
    )?;
    assert_eq!(first["players"], 0);
    assert_eq!(first["rooms"], 0);
    assert_eq!(server.health().await?["pendingConnections"], 0);
    assert!((0.0..=100.0).contains(&first["cpu"].as_f64().unwrap()));
    for key in ["memory", "disk", "incoming", "outgoing"] {
        assert!(first[key].is_number());
    }
    for key in ["memory", "disk"] {
        let total = first["capacity"][key].as_u64().unwrap();
        assert!(total > 0 && total >= first[key].as_u64().unwrap());
    }
    let mut player = Client::connect(&server.url).await?;
    player.room(json!({})).await?;
    let next: Value = serde_json::from_str(
        tokio::time::timeout(WAIT, viewer.next())
            .await?
            .unwrap()?
            .to_text()?,
    )?;
    assert_eq!(next["players"], 1);
    assert_eq!(next["rooms"], 1);
    assert!(next["time"].as_u64() > first["time"].as_u64());
    let initial = std::fs::read_to_string(&file)?;
    assert!(initial.contains("wss://monitor.example/diagnostics"));
    assert!(initial.contains(&first["capacity"].to_string()));
    assert!(!initial.contains(player.id()));
    server.stop().await?;
    let saved = std::fs::read_to_string(&file)?;
    assert_ne!(saved, initial);
    assert!(!saved.contains(player.id()));
    Ok(())
}
