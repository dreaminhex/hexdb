//! Storage and authorization for delegated grants. The shared OAuth record
//! represents the registered client, never a token for a user.
use super::*;
use crate::mcp_client::oauth::{self, Delegated, Exchange, Finish, Pending};

fn session(actor: &Principal) -> Result<blake3::Hash> {
    Ok(blake3::hash(&serde_json::to_vec(&actor.credential)?))
}

fn refused() -> anyhow::Error {
    EngineError::Forbidden("MCP sign-in expired, was refused or no longer matches this connection. Start again.".into()).into()
}

impl HexDBEngine {
    fn mcp_callback(&self) -> Result<String> {
        let base = self.config_value("email.link_url");
        let url = base
            .as_str()
            .and_then(|s| Url::parse(s).ok())
            .filter(|u| {
                u.scheme() == "https"
                    && u.host_str().is_some()
                    && u.password().is_none()
                    && u.username().is_empty()
                    && u.query().is_none()
                    && u.fragment().is_none()
                    && u.path() == "/"
            })
            .ok_or_else(|| invalid("Configure email.link_url with this lattice's public HTTPS origin before signing in."))?;
        Ok(format!("{}{}", url.origin().ascii_serialization(), oauth::CALLBACK))
    }

    async fn mcp_app(&self, stored: &StoredConnection) -> Result<(SecretParts, blake3::Hash)> {
        self.may_open_credentials()?;
        if self.config_value(ENABLED) != true || stored.connection.auth != AuthKind::Oauth {
            bail!(refused());
        }
        let app = self.stored_mcp_grant(&stored.connection.id, SHARED).await?.ok_or_else(refused)?;
        let parts = self.open_mcp_grant(stored, &app)?.map_err(|_| refused())?;
        if parts.client_id.is_none() || parts.token.is_some() {
            bail!(refused());
        }
        Ok((parts, blake3::hash(app.sealed.as_bytes())))
    }

    pub async fn start_mcp_sign_in(&self, id: &str, actor: &Principal) -> Result<Value> {
        if self.config.security.demo_mode {
            actor.require_admin()?;
        }
        let mut term = self.mcp_outbound.subscribe();
        let stored = self.mcp_connection_for(id, actor).await?;
        let c = &stored.connection;
        let callback = self.mcp_callback()?;
        let _permit = self.mcp_outbound.enter(&c.provider).map_err(|_| refused())?;
        let (app, stamp) = self.mcp_app(&stored).await?;
        let (resource, _) = self.mcp_addresses(c)?;
        let scopes = provider(&c.provider).map_or(&[][..], |p| p.scopes);
        let task = oauth::discover(&resource, &c.provider, scopes, self.mcp_local_mock(&resource));
        let server = tokio::select! {
            biased;
            _=term.changed()=>return Err(refused()),
            result=tokio::time::timeout(Limits::default().total,task)=>result.map_err(|_|refused())?.map_err(|_|refused())?,
        };
        self.may_open_credentials()?;
        let pending = Pending {
            user: actor.user_id.clone(),
            session: session(actor)?,
            id: id.to_owned(),
            revision: c.revision,
            app: stamp,
            callback,
            server,
            verifier: Default::default(),
            created: Instant::now(),
        };
        let url = self
            .mcp_sign_ins
            .begin(pending, app.client_id.as_deref().ok_or_else(refused)?)
            .map_err(|_| refused())?;
        self.audit(&actor.login, "integration.mcp.oauth.start", id, json!({"provider":c.provider}))
            .await;
        Ok(json!({"authorization_url":url}))
    }

    pub async fn finish_mcp_sign_in(&self, id: &str, actor: &Principal, finish: Finish) -> Result<McpGrant> {
        if self.config.security.demo_mode {
            actor.require_admin()?;
        }
        let mut term = self.mcp_outbound.subscribe();
        let stored = self.mcp_connection_for(id, actor).await?;
        let c = &stored.connection;
        let pending = self
            .mcp_sign_ins
            .take(&finish, &actor.user_id, session(actor)?, id, &self.mcp_callback()?)
            .map_err(|_| refused())?;
        let (app, stamp) = self.mcp_app(&stored).await?;
        let (resource, _) = self.mcp_addresses(c)?;
        if pending.app != stamp || pending.revision != c.revision || resource.as_str() != pending.server.resource {
            bail!(refused());
        }
        let _permit = self.mcp_outbound.enter(&c.provider).map_err(|_| refused())?;
        let slot = self.mcp_tokens.slot(grant_id(id, &actor.user_id));
        let _lock = slot.lock().await;
        let old = self.stored_mcp_grant(id, &actor.user_id).await?;
        let task = oauth::exchange(
            &pending.server,
            Exchange::Code(&finish.code, &pending),
            app.client_id.as_deref().ok_or_else(refused)?,
            app.client_secret.as_deref(),
            self.mcp_local_mock(&resource),
            c.provider == "stripe",
        );
        self.may_open_credentials()?;
        let (token, refresh, expires) = tokio::select! {
            biased;
            _=term.changed()=>return Err(refused()),
            result=tokio::time::timeout(Limits::default().total,task)=>result.map_err(|_|refused())?.map_err(|_|refused())?,
        };
        let grant = Delegated {
            server: pending.server,
            refresh,
            expires,
            app: stamp.to_hex().to_string(),
        };
        let stored_grant = self.commit_mcp_sign_in(&stored, actor, old.as_ref(), token, grant).await?;
        Ok(stored_grant.view())
    }

    /// Compare the application, user grant and revision under the same lock as
    /// deletion and rotation. A late token response cannot resurrect access.
    async fn commit_mcp_sign_in(
        &self,
        stored: &StoredConnection,
        actor: &Principal,
        old: Option<&StoredGrant>,
        token: String,
        delegated: Delegated,
    ) -> Result<StoredGrant> {
        let _lock = self.integrations_lock.lock().await;
        let id = &stored.connection.id;
        let fresh = crate::users::principal_for(self, &actor.user_id, "mcp").await.map_err(|_| refused())?;
        let now = self.mcp_connection_for(id, &fresh).await?;
        let current = self.stored_mcp_grant(id, &actor.user_id).await?;
        if now.namespace != stored.namespace
            || now.connection.revision != stored.connection.revision
            || current.as_ref().map(|g| &g.sealed) != old.map(|g| &g.sealed)
            || self.mcp_app(&now).await?.1.to_hex().as_str() != delegated.app
        {
            bail!(refused());
        }
        let expires_at = Some(delegated.expires);
        let parts = SecretParts {
            token: Some(token),
            delegated: Some(delegated),
            client_id: None,
            client_secret: None,
        };
        let plain = Zeroizing::new(serde_json::to_vec(&parts)?);
        let time = now_ms();
        let grant = StoredGrant {
            connection_id: id.clone(),
            user_id: actor.user_id.clone(),
            kind: AuthKind::Oauth,
            version: old.map_or(1, |g| g.version + 1),
            state: GrantState::Connected,
            created: old.map_or(time, |g| g.created),
            updated: time,
            sealed: STANDARD.encode(self.lattice_keys.seal(&plain, &binding(stored, &actor.user_id))),
            expires_at,
        };
        self.commit_system(vec![document(GRANTS_TESSELLATION, grant.doc_id(), &grant)?], Vec::new())
            .await?;
        self.audit(&actor.login, "integration.mcp.oauth.grant", id, json!({"version":grant.version}))
            .await;
        Ok(grant)
    }

    /// Refresh under a per-principal lock. Re-read after waiting so a concurrent
    /// refresh can rotate the provider token exactly once.
    pub(super) async fn delegated_target(
        &self,
        stored: &StoredConnection,
        actor: &Principal,
        target: &mut Target,
    ) -> Result<std::result::Result<StoredGrant, Failure>> {
        let c = &stored.connection;
        let slot = self.mcp_tokens.slot(grant_id(&c.id, &actor.user_id));
        let _lock = slot.lock().await;
        let Some(mut old) = self.stored_mcp_grant(&c.id, &actor.user_id).await? else {
            return Ok(Err(Failure::Reauthorize));
        };
        let Ok(parts) = self.open_mcp_grant(stored, &old)? else {
            return Ok(Err(Failure::Reauthorize));
        };
        let (Some(mut grant), Some(mut token)) = (parts.delegated, parts.token) else {
            return Ok(Err(Failure::Reauthorize));
        };
        let (app, stamp) = self.mcp_app(stored).await?;
        if grant.app != stamp.to_hex().as_str() || grant.server.resource != target.endpoint.as_str() {
            return Ok(Err(Failure::Reauthorize));
        }
        if grant.expires <= jiff::Timestamp::now().as_second() + 30 {
            let result = match grant.refresh.as_deref() {
                Some(refresh) => {
                    oauth::exchange(
                        &grant.server,
                        Exchange::Refresh(refresh),
                        app.client_id.as_deref().ok_or_else(refused)?,
                        app.client_secret.as_deref(),
                        self.mcp_local_mock(&target.endpoint),
                        c.provider == "stripe",
                    )
                    .await
                }
                None => Err(Failure::Reauthorize),
            };
            let (access, refresh, expires) = match result {
                Ok(fields) => fields,
                Err(failure) => {
                    if matches!(failure, Failure::Reauthorize | Failure::Denied) {
                        let _lock = self.integrations_lock.lock().await;
                        self.may_open_credentials()?;
                        if self.stored_mcp_grant(&c.id, &actor.user_id).await?.is_some_and(|g| g.sealed == old.sealed) {
                            old.state = GrantState::ReconnectNeeded;
                            self.commit_system(vec![document(GRANTS_TESSELLATION, old.doc_id(), &old)?], Vec::new()).await?;
                        }
                    }
                    return Ok(Err(failure));
                }
            };
            if refresh.is_some() {
                grant.refresh = refresh;
            }
            grant.expires = expires;
            token = access;
            old = self.commit_mcp_sign_in(stored, actor, Some(&old), token.clone(), grant).await?;
        }
        self.may_open_credentials()?;
        target.credential = Some(Secret::from_env(&token));
        Ok(Ok(old))
    }
}
