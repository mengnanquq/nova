// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 添加服务器时“证书校验失败”与“连不上”必须分开：前者重试无用，只能把服务器
//! 证书导入系统信任；后者才该提示检查地址/端口/网络。
//!
//! 两条用例都走真实的 `connect()`（真的发请求、真的握手），不是拿构造出来的
//! `ProviderError` 断言映射表：
//!
//! - 自签名证书 → `AddServerErrorKind::Tls`（修复前这里会是 `Connect`）；
//! - 端口没开 → `AddServerErrorKind::Connect`（不能被误判成 `Tls`）。
//!
//! 测试服务端用的是 `tests/data/self-signed.{crt,key}`：用 openssl 生成的自签名
//! 叶子证书（`CA:FALSE`，SAN 含 `IP:127.0.0.1`），所以失败原因正好是 `UnknownIssuer`
//! ——也就是用户连自签名服务器时会遇到的那一个。同时用 rustls + tokio-rustls
//! （与 reqwest 同一份，见 Cargo.lock）真正把证书发出去：不用 rcgen 生成，
//! 也不用外部 `openssl s_server` 子进程（测试不依赖系统二进制）。

use std::sync::Arc;

use nova_app::Local;
use nova_app::connect::connect;
use nova_app::env::{CredentialMode, Env};
use nova_secrets::SecretString;
use nova_ui::AddServerErrorKind;

const CERT_PEM: &str = include_str!("data/self-signed.crt");
const KEY_PEM: &str = include_str!("data/self-signed.key");

/// 起一个只会握手（不发任何 HTTP 响应）的自签名 HTTPS 服务端，返回基址。
///
/// 证书校验发生在 HTTP 之前，所以服务端不必真的实现 Jellyfin 接口；
/// 握手失败（客户端拒绝证书）后连接被丢掉即可。
async fn start_self_signed_tls_server() -> String {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(CERT_PEM.as_bytes())
        .collect::<Result<_, _>>()
        .expect("测试证书应当是合法 PEM");
    let key = PrivateKeyDer::from_pem_slice(KEY_PEM.as_bytes()).expect("测试私钥应当是合法 PEM");
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("测试证书与私钥应当配得上");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定本地端口");
    let port = listener.local_addr().expect("本地地址").port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // 客户端拒绝证书时会收到告警并断开，这里不必区分原因。
                let _ = acceptor.accept(stream).await;
            });
        }
    });
    format!("https://127.0.0.1:{port}")
}

/// 一台只在测试期间存在的本机 `Local`（内存凭证，不碰钥匙环）。
fn local() -> (tempfile::TempDir, Arc<Local>) {
    let dir = tempfile::tempdir().expect("临时目录");
    let env = Env {
        data_dir: dir.path().to_path_buf(),
        credentials: CredentialMode::Memory,
    };
    let local = Arc::new(Local::open_with(&env, None).expect("打开状态目录"));
    (dir, local)
}

/// 自签名证书：必须落到“证书校验失败”，不能是笼统的“连不上服务器”。
#[tokio::test]
async fn self_signed_certificate_is_reported_as_tls() {
    let url = start_self_signed_tls_server().await;
    let (_dir, local) = local();

    let error = connect(
        local.clone(),
        &url,
        "user",
        SecretString::new("secret".to_owned()),
    )
    .await
    .expect_err("自签名证书必须连接失败");

    assert_eq!(
        error.kind,
        AddServerErrorKind::Tls,
        "自签名证书应当报“证书校验失败”，实际是 {:?}（{}）",
        error.kind,
        error.message()
    );
    // 补充说明来自 rustls 的错误类型，不含地址/令牌/服务端输入。
    let detail = error.detail.unwrap_or_default();
    assert!(detail.contains("证书"), "补充说明要指出证书问题：{detail}");
    assert!(!detail.contains("secret"), "错误信息不能带出密码：{detail}");
    assert!(
        local.db.servers().expect("读服务器").is_empty(),
        "失败的连接不能写服务器记录"
    );
}

/// 端口没开：仍然是“连不上”，不能被证书分类吃掉。
#[tokio::test]
async fn refused_connection_stays_connect() {
    // 绑定后立刻释放：端口在本测试内不会被别人占用，连接会得到 RST。
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定本地端口");
        listener.local_addr().expect("本地地址").port()
    };
    let (_dir, local) = local();

    let error = connect(
        local,
        &format!("http://127.0.0.1:{port}"),
        "user",
        SecretString::new("secret".to_owned()),
    )
    .await
    .expect_err("端口没开必须连接失败");

    assert_eq!(
        error.kind,
        AddServerErrorKind::Connect,
        "端口没开是普通连不上，不是证书问题，实际是 {:?}",
        error.kind
    );
}
