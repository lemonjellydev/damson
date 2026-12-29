//! Fetch one signed list from the build's fixed HTTPS location.
use super::{Download, MAX_BYTES, routing::Res};
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;
use tokio::sync::Semaphore;

const LIST_URL: &str = "https://lemonjellydev.github.io/damson/relays-v1.txt";

pub(super) fn download() -> Download {
    Box::pin(fetch())
}

async fn fetch() -> Res<Vec<u8>> {
    let url = reqwest::Url::parse(LIST_URL).map_err(|_| "roster address")?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("roster address");
    }
    let host = url.domain().ok_or("roster host")?.to_owned();
    let name = host.clone();
    // Bound running resolver calls even if a platform lookup outlives cancellation.
    static DNS: Semaphore = Semaphore::const_new(1);
    let permit = DNS.try_acquire().map_err(|_| "roster lookup pending")?;
    let addresses = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let addresses = (name.as_str(), 443)
            .to_socket_addrs()
            .map_err(|_| "roster lookup")?
            .filter(|a| matches!(a, SocketAddr::V4(v) if damson_relay::is_public_ipv4(*v.ip())))
            .take(8)
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            return Err("no public roster address");
        }
        Ok(addresses)
    })
    .await
    .map_err(|_| "lookup canceled")??;

    // rustls-no-provider requires a process default before Client::build.
    // install_default leaves any existing process provider in place.
    static PROVIDER: std::sync::Once = std::sync::Once::new();
    PROVIDER.call_once(|| {
        let _ = iroh::tls::default_provider()
            .as_ref()
            .clone()
            .install_default();
    });
    let client = reqwest::Client::builder()
        .tls_backend_rustls()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .resolve_to_addrs(&host, &addresses)
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|_| "roster client")?;
    let mut response = client.get(url).send().await.map_err(|_| "roster request")?;
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|len| len > MAX_BYTES as u64)
        || response
            .headers()
            .contains_key(reqwest::header::CONTENT_ENCODING)
    {
        return Err("roster response");
    }
    let mut signed = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "roster body")? {
        if chunk.len() > MAX_BYTES - signed.len() {
            return Err("roster size");
        }
        signed.extend_from_slice(&chunk);
    }
    Ok(signed)
}
