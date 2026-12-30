use serde_json::json;
use std::sync::OnceLock;
use std::time::Duration;

struct Config {
    token: String,
    chat_id: String,
    client: reqwest::Client,
}

fn config() -> Option<&'static Config> {
    static CFG: OnceLock<Option<Config>> = OnceLock::new();
    CFG.get_or_init(|| {
        let token = std::env::var("PRED_TELEGRAM_BOT_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let chat_id = std::env::var("PRED_TELEGRAM_CHAT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .ok()?;
        Some(Config {
            token,
            chat_id,
            client,
        })
    })
    .as_ref()
}

pub fn send(text: String) {
    let Some(cfg) = config() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let url = format!("https://api.telegram.org/bot{}/sendMessage", cfg.token);
    let chat_id = cfg.chat_id.clone();
    let client = cfg.client.clone();
    handle.spawn(async move {
        let body = json!({
            "chat_id": chat_id,
            "text": text,
            "disable_web_page_preview": true,
        });
        let _ = client.post(&url).json(&body).send().await;
    });
}
