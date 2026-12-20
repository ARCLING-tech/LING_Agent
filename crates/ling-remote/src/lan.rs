//! 手机浏览器用同一 HTTPS 域名和设备 Cookie 在局域网访问远程服务。
//! CONNECT 只接受 LING 域名，TLS 终止后目标固定为本机远程网页。
use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{RwLock, Semaphore},
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};



async fn certificate(host: &str, client: &reqwest::Client) -> anyhow::Result<TlsAcceptor> {
    let pem = client
        .get(format!(
            "http://local-tailscaled.sock/localapi/v0/cert/{host}?type=pair"
        ))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let chain = CertificateDer::pem_slice_iter(&pem).collect::<Result<Vec<_>, _>>()?;
    let config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(chain, PrivateKeyDer::from_pem_slice(&pem)?)?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn connect(host: &str, socket: TcpStream, tls: TlsAcceptor, app: axum::Router) -> anyhow::Result<()> {
    socket.set_nodelay(true)?;
    let mut input = BufReader::new(socket);
    let encrypted = timeout(Duration::from_secs(6), async {
        let mut first = true;
        let mut size = 0;
        let mut line = Vec::new();
        loop {
            let bytes = input.fill_buf().await?;
            anyhow::ensure!(!bytes.is_empty());
            let end = bytes.iter().position(|&b| b == b'\n');
            let n = end.map_or(bytes.len(), |i| i + 1);
            size += n;
            anyhow::ensure!(size <= 8192);
            line.extend_from_slice(&bytes[..n]);
            input.consume(n);
            if end.is_none() {
                continue;
            }
            if first {
                anyhow::ensure!(
                    line == format!("CONNECT {host}:443 HTTP/1.1\r\n").as_bytes()
                        || line == format!("CONNECT {host}:443 HTTP/1.0\r\n").as_bytes()
                );
                first = false;
            } else if line == b"\r\n" {
                break;
            }
            line.clear();
        }
        input
            .get_mut()
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await?;
        Ok::<_, anyhow::Error>(tls.accept(input).await?)
    })
    .await??;
    hyper::server::conn::http1::Builder::new()
        .serve_connection(
            hyper_util::rt::TokioIo::new(encrypted),
            hyper_util::service::TowerToHyperService::new(app),
        )
        .with_upgrades()
        .await?;
    Ok(())
}

fn private(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v) if v.is_private() || v.is_link_local())
}

pub(super) async fn serve(app: axum::Router, host: String) {
    let app = app.route(
        "/remote/lan-check",
        axum::routing::get(|| async { ([("cache-control", "no-store")], "ling-lan-v1") }),
    );
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let socket = std::path::PathBuf::from(runtime).join("ling-funnel.sock");
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .unix_socket(socket)
        .timeout(Duration::from_secs(20))
        .build()
    else {
        return;
    };
    let Ok(listener) = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 47839)).await else {
        return;
    };
    let cert = Arc::new(RwLock::new(None));
    let current = cert.clone();
    let domain = host.clone();
    tokio::spawn(async move {
        loop {
            let delay = match certificate(&domain, &client).await {
                Ok(tls) => {
                    *current.write().await = Some(tls);
                    3600
                }
                Err(_) => 30,
            };
            sleep(Duration::from_secs(delay)).await;
        }
    });
    let slots = Arc::new(Semaphore::new(32));
    while let Ok((socket, peer)) = listener.accept().await {
        if !private(peer.ip()) || !socket.local_addr().is_ok_and(|a| private(a.ip())) {
            continue;
        }
        let Some(tls) = cert.read().await.clone() else {
            continue;
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let app = app.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = connect(&host, socket, tls, app).await;
        });
    }
}
