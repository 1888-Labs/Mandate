//! Talking to Fly.io: the connector gateway (outbound calls) and the
//! Sprites management API (checkpointing and restoring the agent).

use reqwest::{Client, Method};

#[derive(Clone)]
pub struct Sprites {
    http: Client,
    gateway_base: String,
    api_base: String,
    token: Option<String>,
}

pub struct Upstream {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl Sprites {
    pub fn new(gateway_base: String, api_base: String, token: Option<String>) -> Self {
        Self {
            http: Client::new(),
            gateway_base,
            api_base,
            token,
        }
    }

    pub fn can_manage(&self) -> bool {
        self.token.is_some()
    }

    /// Forward a call through a connector. Runs inside the Warden Sprite,
    /// so the gateway attaches the provider credential; we never hold it.
    pub async fn forward(
        &self,
        provider: &str,
        connection: &str,
        method: &str,
        path_and_query: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<Upstream, String> {
        let url = format!(
            "{}/{provider}/{connection}/{}",
            self.gateway_base,
            path_and_query.trim_start_matches('/')
        );
        self.send(provider, &url, None, method, content_type, body)
            .await
    }

    /// Call the provider's API directly with a credential the Warden holds.
    /// For running outside a Sprite (Docker, a laptop), where there are no
    /// connectors. The agent still never sees the credential.
    #[allow(clippy::too_many_arguments)]
    pub async fn direct(
        &self,
        provider: &str,
        base: &str,
        token: Option<&str>,
        method: &str,
        path_and_query: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<Upstream, String> {
        let url = format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path_and_query.trim_start_matches('/')
        );
        self.send(provider, &url, token, method, content_type, body)
            .await
    }

    async fn send(
        &self,
        provider: &str,
        url: &str,
        token: Option<&str>,
        method: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<Upstream, String> {
        let method = Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        if !path_survives_parsing(url) {
            return Err("refused: the URL parser would rewrite this path".into());
        }
        let mut req = self.http.request(method, url);
        if provider == "github" {
            req = req
                .header("accept", "application/vnd.github+json")
                .header("user-agent", "mandate-warden");
        }
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        if let Some(ct) = content_type {
            req = req.header("content-type", ct);
        }
        if !body.is_empty() {
            req = req.body(body);
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        let status = res.status().as_u16();
        let content_type = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let body = res.bytes().await.map_err(|e| e.to_string())?.to_vec();
        Ok(Upstream {
            status,
            content_type,
            body,
        })
    }

    /// Checkpoint a Sprite's whole disk. Returns the raw NDJSON progress.
    pub async fn checkpoint(&self, sprite: &str, comment: &str) -> Result<String, String> {
        let url = format!("{}/v1/sprites/{sprite}/checkpoint", self.api_base);
        self.manage(
            Method::POST,
            &url,
            Some(serde_json::json!({ "comment": comment })),
        )
        .await
    }

    pub async fn list_checkpoints(&self, sprite: &str) -> Result<serde_json::Value, String> {
        let url = format!("{}/v1/sprites/{sprite}/checkpoints", self.api_base);
        let text = self.manage(Method::GET, &url, None).await?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    /// A Sprite's network policy: the domains it may and may not reach.
    pub async fn network_policy(&self, sprite: &str) -> Result<serde_json::Value, String> {
        let url = format!("{}/v1/sprites/{sprite}/policy/network", self.api_base);
        let text = self.manage(Method::GET, &url, None).await?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    /// Roll a Sprite's disk back to `checkpoint`. Destructive: it restarts
    /// the Sprite and ends its sessions.
    pub async fn restore(&self, sprite: &str, checkpoint: &str) -> Result<String, String> {
        let url = format!(
            "{}/v1/sprites/{sprite}/checkpoints/{checkpoint}/restore",
            self.api_base
        );
        self.manage(Method::POST, &url, None).await
    }

    async fn manage(
        &self,
        method: Method,
        url: &str,
        json: Option<serde_json::Value>,
    ) -> Result<String, String> {
        let token = self.token.as_ref().ok_or("SPRITES_TOKEN not configured")?;
        let mut req = self.http.request(method, url).bearer_auth(token);
        if let Some(json) = json {
            req = req.json(&json);
        }
        let res = req.send().await.map_err(|e| e.to_string())?;
        let status = res.status();
        let text = res.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("{status}: {text}"));
        }
        Ok(text)
    }
}

/// Whether `url`'s path reaches the network exactly as written. URL parsing
/// resolves `.` and `..`, so a path that changes here would be sent somewhere
/// other than where it was authorized.
pub(crate) fn path_survives_parsing(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let raw = after_scheme.find('/').map_or("/", |i| &after_scheme[i..]);
    let raw = raw.split(['?', '#']).next().unwrap_or(raw);
    parsed.path() == raw
}

#[cfg(test)]
mod tests {
    use super::path_survives_parsing;

    #[test]
    fn rewritten_paths_are_refused() {
        let base = "https://api.sprites.dev/v1/gateway/github/CONN/";
        assert!(path_survives_parsing(&format!(
            "{base}repos/me/ok/contents/a.md?ref=x"
        )));
        assert!(!path_survives_parsing(&format!(
            "{base}repos/me/ok/../../them/repo"
        )));
        assert!(!path_survives_parsing(&format!(
            "{base}repos/me/ok/%2e%2e/%2E%2E/them/repo"
        )));
        assert!(!path_survives_parsing(&format!(
            "{base}repos/me/ok/./contents"
        )));
    }
}
