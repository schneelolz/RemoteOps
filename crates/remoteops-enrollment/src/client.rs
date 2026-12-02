use super::{MAX_SETUP_BYTES, RedeemRequest, RedeemResponse, SetupDocument};
use anyhow::{Context, bail};
use std::time::Duration;
use uuid::Uuid;

/// 构造仅使用指定信任根的 HTTPS 登记连接。
/// # Errors
/// 登记信息或证书无效时返回错误。
pub fn enrollment_client(setup: &SetupDocument) -> anyhow::Result<reqwest::Client> {
    setup.validate()?;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10));
    if let Some(pem) = &setup.enrollment_ca_pem {
        builder = builder.tls_built_in_root_certs(false);
        for certificate in
            reqwest::Certificate::from_pem_bundle(pem.as_bytes()).context("登记服务公开 CA 无效")?
        {
            builder = builder.add_root_certificate(certificate);
        }
    }
    builder.build().context("无法配置 HTTPS 登记连接")
}
/// 兑换一次性授权，并限制响应大小与重定向。
/// # Errors
/// 网络、身份或响应验证失败时返回不含凭据的错误。
pub async fn redeem(
    setup: &SetupDocument,
    id: Uuid,
    secret: &str,
    human: bool,
) -> anyhow::Result<RedeemResponse> {
    let request = RedeemRequest {
        grant_id: setup.grant_id,
        grant_secret: setup.grant_secret.clone(),
        installation_id: id,
        installation_secret: secret.to_owned(),
    };
    let client = enrollment_client(setup)?;
    let send = |kind: Option<&'static str>| {
        let mut post = client.post(&setup.enrollment_url);
        if let Some(kind) = kind {
            post = post.header("x-remoteops-client-kind", kind);
        }
        post.json(&request).send()
    };
    let network_error = |_| anyhow::anyhow!("HTTPS 登记连接失败，请检查地址、网络和证书后重试");
    let mut response = send(human.then_some("human"))
        .await
        .map_err(network_error)?;
    if human && response.status() == reqwest::StatusCode::CONFLICT {
        response = send(Some("human-recover")).await.map_err(network_error)?;
    }
    if !response.status().is_success() {
        if human {
            bail!(match response.status().as_u16() {
                409 => "授权串已在其他设备使用，请联系管理员重新生成",
                410 => "授权串或设备已到期，请联系管理员",
                401 => "授权串无效或已撤销，请联系管理员重新生成",
                429 => "登记请求过于频繁，请稍后重试",
                _ => "中继暂时无法登记，请稍后重试",
            });
        }
        // Never echo server bodies: they may contain attacker-controlled reflected credentials.
        bail!(
            "登记失败（HTTP {}）；请检查安装码状态，已领取安装请保留恢复状态重试",
            response.status().as_u16()
        );
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("登记响应中断；保留恢复状态后重试")?
    {
        if body.len() + chunk.len() > MAX_SETUP_BYTES {
            bail!("登记响应过大");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("登记响应格式无效；保留恢复状态后重试"))
}
/// 核对兑换结果的设备、身份、地址与证书。
/// # Errors
/// 任何与原始登记目标不一致的返回均被拒绝。
pub fn validate_response(
    setup: &SetupDocument,
    id: Uuid,
    response: &RedeemResponse,
) -> anyhow::Result<()> {
    if response.installation_id != id
        || response.owner_id.as_uuid().is_nil()
        || response.relay != setup.relay
        || response.server_name != setup.server_name
        || response.relay_ca_pem != setup.relay_ca_pem
    {
        bail!("登记响应与预览的安装目标不一致，拒绝使用");
    }
    Ok(())
}
