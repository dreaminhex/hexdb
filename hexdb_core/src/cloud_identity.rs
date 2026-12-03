//! Cloud workload identity: credentials from where the hex runs instead of long-lived keys.
//!
//! AWS (S3 and KMS), in the order the AWS SDKs use: the `AWS_ACCESS_KEY_ID` and
//! `AWS_SECRET_ACCESS_KEY` variables; a web identity token (`AWS_WEB_IDENTITY_TOKEN_FILE` and
//! `AWS_ROLE_ARN`: EKS IAM roles for service accounts) exchanged with STS; the container
//! credentials endpoint (ECS task roles, EKS Pod Identity); the EC2 instance profile (IMDSv2).
//!
//! Azure (Key Vault): a client secret (`AZURE_CLIENT_SECRET`); a federated token
//! (`AZURE_FEDERATED_TOKEN_FILE`: AKS workload identity); the managed identity endpoint of
//! App Service and Container Apps (`IDENTITY_ENDPOINT`); the VM's managed identity (IMDS).
//! `AZURE_CLIENT_ID` picks a user-assigned identity.
//!
//! Temporary credentials are kept until five minutes before they expire. Nothing here is
//! logged or stored.

use crate::sigv4::uri_encode;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::Mutex;

/// Refresh this long before a temporary credential expires.
const REFRESH_MS: i64 = 5 * 60 * 1000;
/// Instance metadata answers at once or not at all (off a cloud machine, nothing listens).
const METADATA_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    /// Milliseconds since the epoch; None for keys that don't expire.
    pub expires: Option<i64>,
    /// Where they came from, for messages: "environment", "web identity", "container", "instance profile".
    pub source: &'static str,
}

impl std::fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the secret or the token.
        f.debug_struct("AwsCredentials").field("access_key_id", &self.access_key_id).field("source", &self.source).field("expires", &self.expires).finish_non_exhaustive()
    }
}

static AWS: LazyLock<Mutex<Option<AwsCredentials>>> = LazyLock::new(|| Mutex::new(None));
static AZURE: LazyLock<Mutex<HashMap<String, (String, i64)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn fresh(expires: Option<i64>) -> bool {
    expires.is_none_or(|at| at - now_ms() > REFRESH_MS)
}

fn client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(crate::crypt::http_client().timeout(timeout).connect_timeout(timeout).build()?)
}

fn parse_time(value: &str) -> Option<i64> {
    value.trim().parse::<jiff::Timestamp>().ok().map(|t| t.as_millisecond())
}

/// The AWS credentials this hex runs with. Errors say which sources were tried.
pub async fn aws_credentials() -> Result<AwsCredentials> {
    // Keys in the environment win, and are read each time (they can change on a restart only,
    // but reading is free).
    if let (Some(id), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Ok(AwsCredentials { access_key_id: id, secret_access_key: secret, session_token: env("AWS_SESSION_TOKEN"), expires: None, source: "environment" });
    }
    let mut cached = AWS.lock().await;
    if let Some(c) = cached.as_ref().filter(|c| fresh(c.expires)) {
        return Ok(c.clone());
    }
    let found = if let (Some(file), Some(role)) = (env("AWS_WEB_IDENTITY_TOKEN_FILE"), env("AWS_ROLE_ARN")) {
        web_identity(&file, &role).await.context("AWS web identity (AWS_WEB_IDENTITY_TOKEN_FILE)")?
    } else if env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_some() || env("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_some() {
        container().await.context("AWS container credentials (AWS_CONTAINER_CREDENTIALS_*)")?
    } else {
        let tried = "AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, AWS_WEB_IDENTITY_TOKEN_FILE, AWS_CONTAINER_CREDENTIALS_*";
        if env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
            bail!("no AWS credentials: none of {} is set, and AWS_EC2_METADATA_DISABLED is true", tried);
        }
        instance_profile().await.with_context(|| format!("no AWS credentials: none of {} is set, and the EC2 instance profile", tried))?
    };
    *cached = Some(found.clone());
    Ok(found)
}

/// EKS IAM roles for service accounts: the projected token for the role, from STS.
async fn web_identity(file: &str, role: &str) -> Result<AwsCredentials> {
    let token = std::fs::read_to_string(file).with_context(|| format!("can't read {}", file))?;
    let base = env("AWS_ENDPOINT_URL_STS").unwrap_or_else(|| match env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")) {
        Some(region) => format!("https://sts.{}.amazonaws.com", region),
        None => "https://sts.amazonaws.com".to_string(),
    });
    let session = env("AWS_ROLE_SESSION_NAME").unwrap_or_else(|| format!("hexdb-{}", ulid::Ulid::generate().to_string().to_ascii_lowercase()));
    let form = format!(
        "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleArn={}&RoleSessionName={}&WebIdentityToken={}",
        uri_encode(role),
        uri_encode(&session),
        uri_encode(token.trim())
    );
    let response = client(Duration::from_secs(20))?
        .post(format!("{}/", base.trim_end_matches('/')))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .with_context(|| format!("couldn't reach STS at {}", base))?;
    let status = response.status();
    let body = response.bytes().await?;
    if !status.is_success() {
        bail!("STS answered {}: {}", status.as_u16(), String::from_utf8_lossy(&body).chars().take(300).collect::<String>());
    }
    parse_sts(&body)
}

fn parse_sts(body: &[u8]) -> Result<AwsCredentials> {
    let root = crate::extract::xml::parse(body).ok_or_else(|| anyhow!("STS's answer isn't XML"))?;
    let credentials = root.find("Credentials").ok_or_else(|| anyhow!("STS answered without Credentials"))?;
    let field = |name: &str| credentials.find(name).map(|n| n.text.trim().to_string()).filter(|t| !t.is_empty());
    Ok(AwsCredentials {
        access_key_id: field("AccessKeyId").ok_or_else(|| anyhow!("STS answered without an AccessKeyId"))?,
        secret_access_key: field("SecretAccessKey").ok_or_else(|| anyhow!("STS answered without a SecretAccessKey"))?,
        session_token: field("SessionToken"),
        expires: field("Expiration").and_then(|t| parse_time(&t)),
        source: "web identity",
    })
}

/// ECS task roles and EKS Pod Identity.
async fn container() -> Result<AwsCredentials> {
    let url = match env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
        Some(relative) => format!("http://169.254.170.2{}", relative),
        None => env("AWS_CONTAINER_CREDENTIALS_FULL_URI").unwrap_or_default(),
    };
    let mut request = client(Duration::from_secs(5))?.get(&url);
    let token = match env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
        Some(file) => Some(std::fs::read_to_string(&file).with_context(|| format!("can't read {}", file))?.trim().to_string()),
        None => env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
    };
    if let Some(token) = token {
        request = request.header("authorization", token);
    }
    let response = request.send().await.with_context(|| format!("couldn't reach {}", url))?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        bail!("the container credentials endpoint answered {}: {}", status.as_u16(), text.chars().take(300).collect::<String>());
    }
    parse_credentials_json(&text, "container")
}

/// The JSON both the container endpoint and IMDS answer with.
fn parse_credentials_json(text: &str, source: &'static str) -> Result<AwsCredentials> {
    let json: Value = serde_json::from_str(text).context("the credentials aren't JSON")?;
    let field = |name: &str| json[name].as_str().map(str::to_string).filter(|t| !t.is_empty());
    Ok(AwsCredentials {
        access_key_id: field("AccessKeyId").ok_or_else(|| anyhow!("the answer has no AccessKeyId"))?,
        secret_access_key: field("SecretAccessKey").ok_or_else(|| anyhow!("the answer has no SecretAccessKey"))?,
        session_token: field("Token"),
        expires: field("Expiration").and_then(|t| parse_time(&t)),
        source,
    })
}

/// The EC2 instance profile, through IMDSv2 (a session token first).
async fn instance_profile() -> Result<AwsCredentials> {
    let base = env("AWS_EC2_METADATA_SERVICE_ENDPOINT").unwrap_or_else(|| "http://169.254.169.254".into());
    let base = base.trim_end_matches('/');
    let http = client(METADATA_TIMEOUT)?;
    let token = http
        .put(format!("{}/latest/api/token", base))
        .header("x-aws-ec2-metadata-token-ttl-seconds", "21600")
        .send()
        .await
        .context("no EC2 instance metadata service (not on EC2, or IMDS is off)")?;
    if !token.status().is_success() {
        bail!("EC2 instance metadata refused a session token ({})", token.status().as_u16());
    }
    let token = token.text().await?;
    let get = |path: String| http.get(format!("{}{}", base, path)).header("x-aws-ec2-metadata-token", token.clone()).send();
    let roles = get("/latest/meta-data/iam/security-credentials/".into()).await?;
    if !roles.status().is_success() {
        bail!("this EC2 instance has no instance profile (IMDS answered {})", roles.status().as_u16());
    }
    let role = roles.text().await?.lines().next().map(str::trim).unwrap_or_default().to_string();
    if role.is_empty() {
        bail!("this EC2 instance has no instance profile");
    }
    let response = get(format!("/latest/meta-data/iam/security-credentials/{}", uri_encode(&role))).await?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        bail!("IMDS answered {} for role {}", status.as_u16(), role);
    }
    parse_credentials_json(&text, "instance profile")
}

/// An Entra ID access token for `resource` (`https://vault.azure.net`). Errors say which sources were tried.
pub async fn azure_token(resource: &str) -> Result<String> {
    // Per resource and identity (a different client or authority is a different token).
    let key = format!("{}|{}|{}", resource, env("AZURE_CLIENT_ID").unwrap_or_default(), env("AZURE_AUTHORITY_HOST").unwrap_or_default());
    let mut cache = AZURE.lock().await;
    if let Some((token, _)) = cache.get(&key).filter(|(_, e)| fresh(Some(*e))) {
        return Ok(token.clone());
    }
    let client_id = env("AZURE_CLIENT_ID");
    let (token, expires) = if let (Some(secret), Some(tenant), Some(id)) = (env("AZURE_CLIENT_SECRET"), env("AZURE_TENANT_ID"), client_id.as_deref()) {
        entra(&tenant, &format!("client_id={}&client_secret={}", uri_encode(id), uri_encode(&secret)), resource).await.context("Entra ID (AZURE_CLIENT_SECRET)")?
    } else if let (Some(file), Some(tenant), Some(id)) = (env("AZURE_FEDERATED_TOKEN_FILE"), env("AZURE_TENANT_ID"), client_id.as_deref()) {
        let assertion = std::fs::read_to_string(&file).with_context(|| format!("can't read {}", file))?;
        let form = format!(
            "client_id={}&client_assertion_type={}&client_assertion={}",
            uri_encode(id),
            uri_encode("urn:ietf:params:oauth:client-assertion-type:jwt-bearer"),
            uri_encode(assertion.trim())
        );
        entra(&tenant, &form, resource).await.context("Entra ID workload identity (AZURE_FEDERATED_TOKEN_FILE)")?
    } else if let (Some(endpoint), Some(header)) = (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER")) {
        let mut url = format!("{}?api-version=2019-08-01&resource={}", endpoint, uri_encode(resource));
        if let Some(id) = &client_id {
            url.push_str(&format!("&client_id={}", uri_encode(id)));
        }
        let request = client(Duration::from_secs(10))?.get(&url).header("x-identity-header", header);
        managed_identity(request).await.context("the managed identity endpoint (IDENTITY_ENDPOINT)")?
    } else {
        let mut url = format!("http://169.254.169.254/metadata/identity/oauth2/token?api-version=2018-02-01&resource={}", uri_encode(resource));
        if let Some(id) = &client_id {
            url.push_str(&format!("&client_id={}", uri_encode(id)));
        }
        let request = client(METADATA_TIMEOUT)?.get(&url).header("metadata", "true");
        managed_identity(request)
            .await
            .context("no Azure credentials: none of AZURE_CLIENT_SECRET, AZURE_FEDERATED_TOKEN_FILE, IDENTITY_ENDPOINT is set, and the VM's managed identity")?
    };
    cache.insert(key, (token.clone(), expires));
    Ok(token)
}

/// The client-credentials grant, with a secret or a federated assertion.
async fn entra(tenant: &str, credential: &str, resource: &str) -> Result<(String, i64)> {
    let authority = env("AZURE_AUTHORITY_HOST").unwrap_or_else(|| "https://login.microsoftonline.com".into());
    let url = format!("{}/{}/oauth2/v2.0/token", authority.trim_end_matches('/'), uri_encode(tenant));
    let form = format!("grant_type=client_credentials&{}&scope={}", credential, uri_encode(&format!("{}/.default", resource.trim_end_matches('/'))));
    let response = client(Duration::from_secs(20))?.post(&url).header("content-type", "application/x-www-form-urlencoded").body(form).send().await.context("couldn't reach Entra ID")?;
    let status = response.status();
    let text = response.text().await?;
    let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        let message = json["error_description"].as_str().unwrap_or(text.as_str());
        bail!("Entra ID answered {} {}: {}", status.as_u16(), json["error"].as_str().unwrap_or_default(), message.chars().take(300).collect::<String>());
    }
    token_from(&json)
}

async fn managed_identity(request: reqwest::RequestBuilder) -> Result<(String, i64)> {
    let response = request.send().await.context("no managed identity endpoint answered")?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        bail!("the managed identity endpoint answered {}: {}", status.as_u16(), text.chars().take(300).collect::<String>());
    }
    token_from(&serde_json::from_str(&text).context("the managed identity's answer isn't JSON")?)
}

/// `access_token` with `expires_on` (epoch seconds, a string from managed identity) or `expires_in`.
fn token_from(json: &Value) -> Result<(String, i64)> {
    let token = json["access_token"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| anyhow!("the answer has no access token"))?;
    let seconds = |v: &Value| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
    let expires = match (seconds(&json["expires_on"]), seconds(&json["expires_in"])) {
        (Some(on), _) => on * 1000,
        (None, Some(within)) => now_ms() + within * 1000,
        // Unknown: refresh at the next use after a while (tokens last an hour or more).
        (None, None) => now_ms() + REFRESH_MS + 10 * 60 * 1000,
    };
    Ok((token.to_string(), expires))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_sts_answers() {
        let body = br#"<AssumeRoleWithWebIdentityResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/"><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>ASIAEXAMPLE</AccessKeyId><SecretAccessKey>secret</SecretAccessKey><SessionToken>token</SessionToken><Expiration>2026-12-03T23:00:00Z</Expiration></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>"#;
        let c = parse_sts(body).unwrap();
        assert_eq!((c.access_key_id.as_str(), c.secret_access_key.as_str(), c.session_token.as_deref()), ("ASIAEXAMPLE", "secret", Some("token")));
        assert_eq!(c.expires, parse_time("2026-12-03T23:00:00Z"));
        assert!(parse_sts(b"<Error><Code>AccessDenied</Code></Error>").is_err());
    }

    #[test]
    fn reads_container_and_instance_answers() {
        let c = parse_credentials_json(r#"{"AccessKeyId":"ASIA1","SecretAccessKey":"s","Token":"t","Expiration":"2026-12-03T23:00:00Z","Code":"Success"}"#, "container").unwrap();
        assert_eq!((c.access_key_id.as_str(), c.session_token.as_deref(), c.source), ("ASIA1", Some("t"), "container"));
        assert!(c.expires.is_some());
        assert!(parse_credentials_json(r#"{"Code":"Failure"}"#, "container").is_err());
        assert!(!format!("{:?}", c).contains("\"s\""), "no secret in Debug");
    }

    #[test]
    fn reads_entra_and_managed_identity_tokens() {
        let (token, expires) = token_from(&serde_json::json!({ "access_token": "a", "expires_on": "1900000000" })).unwrap();
        assert_eq!((token.as_str(), expires), ("a", 1_900_000_000_000));
        let (_, expires) = token_from(&serde_json::json!({ "access_token": "b", "expires_in": 3600 })).unwrap();
        assert!(expires > now_ms() + 3_500_000);
        assert!(token_from(&serde_json::json!({ "error": "x" })).is_err());
        assert!(fresh(None) && !fresh(Some(now_ms() + 60_000)) && fresh(Some(now_ms() + 3_600_000)));
    }
}
