//! Verifying identity provider tokens.

use super::*;

pub struct Oidc {
    pub issuer: String,
    pub client_id: Option<String>,
    /// `aud` target: `audience`, else `client_id`; required.
    expected_aud: String,
    pub groups_claim: String,
    pub admin_groups: Vec<String>,
    pub editor_groups: Vec<String>,
    http: reqwest::Client,
    cache: parking_lot::Mutex<KeyCache>,
    /// One JWKS fetch at a time. Validations that hit the key cache never wait on it.
    refresh_gate: Mutex<()>,
}

#[derive(Default)]
struct KeyCache {
    jwks_uri: Option<String>,
    keys: HashMap<String, DecodingKey>,
    fetched: Option<Instant>,
}

impl Oidc {
    /// Require `audience` or `client_id`; otherwise other apps' tokens are accepted.
    pub fn new(
        issuer: String,
        client_id: Option<String>,
        audience: Option<String>,
        groups_claim: String,
        admin_groups: Vec<String>,
        editor_groups: Vec<String>,
    ) -> anyhow::Result<Self> {
        let expected_aud = audience
            .clone()
            .or_else(|| client_id.clone())
            .filter(|a| !a.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("OIDC is configured without an audience or client id: set oidc_audience or oidc_client_id so tokens meant for other applications are refused"))?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(format!("{}-server", crate::BRAND_SLUG))
            .build()
            .expect("http client");
        Ok(Self {
            issuer,
            client_id,
            expected_aud,
            groups_claim,
            admin_groups,
            editor_groups,
            http,
            cache: Default::default(),
            refresh_gate: Mutex::new(()),
        })
    }

    /// The org role these sign-in groups give, if any.
    pub fn org_role_for(&self, groups: &[String]) -> Option<OrgRole> {
        if groups.iter().any(|g| self.admin_groups.contains(g)) {
            Some(OrgRole::Admin)
        } else if groups.iter().any(|g| self.editor_groups.contains(g)) {
            Some(OrgRole::Editor)
        } else {
            None
        }
    }

    /// GET with size cap; discovery/keys are small; don't buffer unbounded.
    async fn get_limited(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        const MAX: usize = 1 << 20;
        let mut resp = self.http.get(url).send().await?.error_for_status()?;
        anyhow::ensure!(
            resp.content_length().is_none_or(|n| n <= MAX as u64),
            "response from {url} is larger than 1 MiB"
        );
        // Read in chunks and stop at the cap, rather than buffering whatever arrives first.
        let mut out = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            anyhow::ensure!(
                out.len() + chunk.len() <= MAX,
                "response from {url} is larger than 1 MiB"
            );
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    async fn fetch_keys(
        &self,
        known_uri: Option<String>,
    ) -> anyhow::Result<(Option<String>, Vec<(String, DecodingKey)>)> {
        let uri = match known_uri {
            Some(u) => u,
            None => {
                let url = format!(
                    "{}/.well-known/openid-configuration",
                    self.issuer.trim_end_matches('/')
                );
                let doc: Value = serde_json::from_slice(&self.get_limited(&url).await?)?;
                if let Some(iss) = doc["issuer"].as_str() {
                    anyhow::ensure!(
                        iss.trim_end_matches('/') == self.issuer.trim_end_matches('/'),
                        "the discovery document names a different issuer"
                    );
                }
                match doc["jwks_uri"].as_str() {
                    Some(u) => u.to_string(),
                    None => return Ok((None, vec![])),
                }
            }
        };
        let set: JwkSet = serde_json::from_slice(&self.get_limited(&uri).await?)?;
        let keys = set
            .keys
            .iter()
            .filter_map(|jwk| {
                DecodingKey::from_jwk(jwk)
                    .ok()
                    .map(|k| (jwk.common.key_id.clone().unwrap_or_default(), k))
            })
            .collect();
        Ok((Some(uri), keys))
    }

    fn lookup(&self, kid: Option<&str>) -> Option<DecodingKey> {
        let c = self.cache.lock();
        match kid {
            Some(k) => c.keys.get(k).cloned(),
            None if c.keys.len() == 1 => c.keys.values().next().cloned(),
            None => None,
        }
    }

    /// Fetch `kid`; refresh once/min; single fetch; no lock across network.
    async fn key_for(&self, kid: Option<&str>) -> Option<DecodingKey> {
        if let Some(k) = self.lookup(kid) {
            return Some(k);
        }
        let _gate = self.refresh_gate.lock().await;
        // Another request may have refreshed while we waited.
        if let Some(k) = self.lookup(kid) {
            return Some(k);
        }
        let uri = {
            let mut c = self.cache.lock();
            if c.fetched
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
            {
                return None;
            }
            c.fetched = Some(Instant::now());
            c.jwks_uri.clone()
        };
        match self.fetch_keys(uri).await {
            Ok((uri, keys)) => {
                let mut c = self.cache.lock();
                // Empty key set isn't rotation; keep old keys.
                if uri.is_some() && !keys.is_empty() {
                    c.jwks_uri = uri;
                    c.keys = keys.into_iter().collect();
                }
            }
            Err(e) => tracing::warn!("jwks fetch failed: {e}"),
        }
        self.lookup(kid)
    }

    pub async fn validate(&self, token: &str) -> Result<Value, ApiError> {
        let header = decode_header(token).map_err(|_| ApiError::unauthorized())?;
        if !matches!(
            header.alg,
            Algorithm::RS256
                | Algorithm::RS384
                | Algorithm::RS512
                | Algorithm::PS256
                | Algorithm::PS384
                | Algorithm::PS512
                | Algorithm::ES256
                | Algorithm::ES384
                | Algorithm::EdDSA
        ) {
            return Err(ApiError::unauthorized());
        }
        let key = self
            .key_for(header.kid.as_deref())
            .await
            .ok_or_else(ApiError::unauthorized)?;
        let mut v = Validation::new(header.alg);
        v.set_issuer(&[&self.issuer]);
        v.set_audience(&[&self.expected_aud]);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.validate_nbf = true;
        decode::<Value>(token, &key, &v)
            .map(|d| d.claims)
            .map_err(|e| {
                tracing::debug!("jwt rejected: {e}");
                ApiError::unauthorized()
            })
    }
}
