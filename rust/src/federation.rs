//! Tailscale workload identity federation: trades an OIDC token, such as one from
//! a Cloudflare `oidc_tokens` binding, for a single-use auth key.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::timeout;
use url::{Url, form_urlencoded};
use worker::{Fetch, Headers, Method, Request, RequestInit, RequestRedirect};

use crate::{describe, options::IdToken, resolve};

const TAILSCALE_API: &str = "https://api.tailscale.com";
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Federation {
    pub client_id: String,
    pub id_token: IdToken,
    /// The control server, if it isn't Tailscale's.
    pub api: Option<Url>,
    pub tags: Vec<String>,
    pub ephemeral: bool,
    pub preauthorized: bool,
}

impl Federation {
    pub async fn mint_auth_key(&self) -> Result<String, String> {
        // Each token lives five minutes, so get a new one for every attempt.
        let token = async { resolve(self.id_token.get_token()?).await };
        let token = token.await.map_err(|e| describe(&e))?;
        let token = token.as_string().ok_or("idToken returned no token")?;

        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.client_id)
            .append_pair("jwt", &token)
            .finish();
        let exchanged = self
            .post(
                "token exchange",
                "/api/v2/oauth/token-exchange",
                &[("content-type", "application/x-www-form-urlencoded")],
                form,
            )
            .await?;
        let access_token = exchanged["access_token"]
            .as_str()
            .ok_or("Tailscale token exchange returned no access token")?;

        let created = self
            .post(
                "auth key creation",
                "/api/v2/tailnet/-/keys",
                &[
                    ("authorization", &format!("Bearer {access_token}")),
                    ("content-type", "application/json"),
                ],
                json!({ "capabilities": { "devices": { "create": {
                    "reusable": false,
                    "ephemeral": self.ephemeral,
                    "preauthorized": self.preauthorized,
                    "tags": self.tags,
                } } } })
                .to_string(),
            )
            .await?;
        let key = created["key"].as_str();
        Ok(key
            .ok_or("Tailscale auth key creation returned no key")?
            .into())
    }

    async fn post(
        &self,
        what: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Result<Value, String> {
        let api = self.api.as_ref().map_or(TAILSCALE_API, Url::as_str);
        let url = format!("{}{path}", api.trim_end_matches('/'));
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(Headers::from_iter(headers.iter().copied()))
            // Never follow a redirect: it would carry the credentials to another host.
            .with_redirect(RequestRedirect::Manual)
            .with_body(Some(body.into()));

        let exchange = async {
            let request = Request::new_with_init(&url, &init)?;
            let mut response = Fetch::Request(request).send().await?;
            Ok::<_, worker::Error>((response.status_code(), response.text().await?))
        };
        let (status, body) = timeout(TIMEOUT, exchange)
            .await
            .map_err(|_| format!("Tailscale {what} timed out"))?
            .map_err(|e| format!("Tailscale {what} failed: {e}"))?;
        if !(200..300).contains(&status) {
            let detail: String = body.trim().chars().take(200).collect();
            return Err(format!("Tailscale {what} failed: HTTP {status} {detail}"));
        }
        serde_json::from_str(&body).map_err(|e| format!("Tailscale {what}: {e}"))
    }
}
