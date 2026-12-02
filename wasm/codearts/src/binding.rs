//! 当前调用绑定账号、宿主冻结身份与完整凭据摘要。摘要只放账号私有状态，不公开。

use agent2api_wasm_sdk::{self as sdk, Result, Value};
use serde::{Deserialize, Serialize};

use crate::{credentials::Credential, errors, util};

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    provider: String,
    account: String,
    host_identity: String,
    declared_identity: String,
    credential_digest: String,
}

const ROTATED_TOKEN_KEYS: &[&str] = &[
    "access_key_id",
    "accessToken",
    "secret_access_key",
    "security_token",
    "refresh_token",
    "refreshToken",
    "expires_at",
    "expiration",
    "expiresAt",
    "needsRelogin",
    "needsReloginReason",
];

const NESTED_CREDENTIAL_KEYS: &[&str] = &["codearts_provider_credential", "credential", "auth"];

/// 生成用于绑定校验与缓存归属的会话级凭据快照：
/// 对具备稳定身份与完整 OAuth 续期材料的账号，剔除后台自动续期会轮换的短期 STS 令牌，
/// 保留账号身份、导入代次与长期 PKCE/DPoP 授权材料，避免同会话续期误判为换号或清空目录缓存；
/// 无续期材料的快照凭据保持整包严格比对。
fn session_secret(raw_secret: &Value, credential: &Credential) -> Value {
    if credential.stable_identity().is_none() || !credential.refresh_material_complete() {
        return raw_secret.clone();
    }
    let mut normalized = raw_secret.clone();
    let strip = |map: &mut serde_json::Map<String, Value>| {
        for key in ROTATED_TOKEN_KEYS {
            map.remove(*key);
        }
    };
    if let Some(root) = normalized.as_object_mut() {
        strip(root);
        for key in NESTED_CREDENTIAL_KEYS {
            if let Some(Value::Object(nested)) = root.get_mut(*key) {
                strip(nested);
            }
        }
    }
    normalized
}

pub struct Account {
    pub credential: Credential,
    pub binding: Binding,
    pub needs_relogin: bool,
    pub(crate) raw_secret: Value,
    session_secret: Value,
}

fn needs_relogin(record: &Value) -> bool {
    record["needsRelogin"] == true
        || record["public"]["needsRelogin"] == true
        || record["secret"]["needsRelogin"] == true
}

fn validate_record(record: &Value, allow_disabled: bool) -> Result<()> {
    if record["provider"].as_str() != Some("codearts") || !record["secret"].is_object() {
        return Err(util::invalidated());
    }
    if !allow_disabled && sdk::account_disabled(record) {
        return Err(agent2api_wasm_sdk::Error::http(
            409,
            "CodeArts 账号已停用，已停止本次只读查询；未继续请求或保存新结果",
        )
        .with_code("codearts_account_disabled"));
    }
    Ok(())
}

impl Account {
    pub fn current() -> Result<Self> {
        Self::read(false)
    }

    pub fn current_refresh() -> Result<Self> {
        Self::read(true)
    }

    fn read(allow_disabled: bool) -> Result<Self> {
        let record = sdk::account().map_err(errors::host)?;
        validate_record(&record, allow_disabled)?;
        let id = record["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 512 && !id.contains('\0'))
            .ok_or_else(util::invalidated)?;
        let host_identity = record["identity"]
            .as_str()
            .filter(|identity| {
                !identity.is_empty() && identity.len() <= 512 && !identity.contains('\0')
            })
            .ok_or_else(util::invalidated)?;
        let raw_secret = record["secret"].clone();
        let credential = Credential::parse(&raw_secret)?;
        // 摘要包括导入代次、完整长期授权材料与身份，账号重新导入或重新登录不会悄悄复用旧目录，
        // 同时允许同一 OAuth 会话的后台短期 STS 续期。
        let session_secret = session_secret(&raw_secret, &credential);
        let bytes = serde_json::to_vec(&session_secret)
            .map_err(|_| errors::protocol("CodeArts 账号摘要无法计算"))?;
        let binding = Binding {
            provider: "codearts".into(),
            account: id.into(),
            host_identity: host_identity.into(),
            declared_identity: credential.identity(),
            credential_digest: util::digest(&[&bytes]),
        };
        // 旧原生失效标记可能在宿主公开视图，不随secret摊平；只认明确true，不从JWT猜测。
        let needs_relogin = needs_relogin(&record);
        Ok(Self {
            credential,
            binding,
            needs_relogin,
            raw_secret,
            session_secret,
        })
    }

    pub fn unchanged(&self) -> Result<()> {
        self.check_unchanged(false).map(|_| ())
    }

    /// 核对账号仍属于同一启用中的授权会话；若后台仅刷新了短期 STS 令牌，同步更新内存凭据以便后续签名使用最新令牌。
    pub fn sync_unchanged(&mut self) -> Result<()> {
        let (credential, raw_secret) = self.check_unchanged(false)?;
        self.credential = credential;
        self.raw_secret = raw_secret;
        Ok(())
    }

    pub fn unchanged_refresh(&self) -> Result<()> {
        self.check_unchanged(true).map(|_| ())
    }

    fn check_unchanged(&self, allow_disabled: bool) -> Result<(Credential, Value)> {
        let record = sdk::account().map_err(errors::host)?;
        validate_record(&record, allow_disabled)?;
        if record["id"].as_str() != Some(self.binding.account.as_str())
            || record["identity"].as_str() != Some(self.binding.host_identity.as_str())
            || needs_relogin(&record) != self.needs_relogin
        {
            return Err(util::invalidated());
        }
        let latest_secret = record["secret"].clone();
        if latest_secret == self.raw_secret {
            return Ok((self.credential.clone(), latest_secret));
        }
        let latest_credential = Credential::parse(&latest_secret).map_err(|_| util::invalidated())?;
        if latest_credential.identity() != self.binding.declared_identity
            || session_secret(&latest_secret, &latest_credential) != self.session_secret
        {
            return Err(util::invalidated());
        }
        Ok((latest_credential, latest_secret))
    }

    pub fn readable(&self) -> Result<()> {
        self.credential.require_readable(util::now()?)
    }
}

pub fn has_account(params: &Value) -> bool {
    params["account"]
        .as_str()
        .is_some_and(|account| !account.is_empty())
}
