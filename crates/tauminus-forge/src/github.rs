// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `https://github.com/<owner>.png` over HTTPS.
//!
//! The request names the owner and nothing else. The client keeps no
//! cookies (reqwest is built without a cookie store), sends no referrer,
//! reads no proxy from the environment, and follows at most 3 redirects,
//! each only to `https` on github.com or the avatar host. The whole call
//! ends after 20 s. The body is read in chunks and dropped once it reaches
//! 512 KiB, and it must start with a PNG, JPEG or WebP signature.

use std::sync::Arc;
use std::time::Duration;

use reqwest::{Client, ClientBuilder, StatusCode, Url, header, redirect};
use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt;
use tauminus_app::avatars::{AvatarFetchError, AvatarSource};
use tauminus_app::ports::BoxFuture;
use tauminus_domain::forge::{GithubOwner, ImageKind, MAX_AVATAR_BYTES};

/// Where github.com sends an avatar request.
pub const AVATAR_HOST: &str = "avatars.githubusercontent.com";
const FORGE_HOST: &str = "github.com";
/// The whole request, redirects and body included.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 3;
/// The tree draws avatars at 16 px; 64 covers a 4x screen.
const SIZE: u32 = 64;

/// The avatar URL of `owner`. The owner is a checked login, so it adds no
/// path segment, query or host.
#[must_use]
pub fn avatar_url(owner: &GithubOwner) -> String {
    avatar_url_at(&format!("https://{FORGE_HOST}"), owner)
}

fn avatar_url_at(base: &str, owner: &GithubOwner) -> String {
    format!("{base}/{owner}.png?size={SIZE}")
}

/// Whether a redirect to `url` may be followed: `https` on the default port
/// to github.com or the avatar host, with no user or password.
#[must_use]
pub fn redirect_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.host_str(), Some(FORGE_HOST | AVATAR_HOST))
}

/// The avatar source over HTTPS.
#[derive(Debug)]
pub struct GithubAvatars {
    client: Result<Client, String>,
    /// `https://github.com`; a local server in tests.
    base: String,
    /// Where a redirect may go: [`redirect_allowed`].
    allowed: fn(&Url) -> bool,
}

impl Default for GithubAvatars {
    fn default() -> Self {
        Self::new()
    }
}

impl GithubAvatars {
    /// A client that cannot be built makes every fetch fail; the tree then
    /// shows its icons.
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: client(),
            base: format!("https://{FORGE_HOST}"),
            allowed: redirect_allowed,
        }
    }

    async fn get(&self, owner: &GithubOwner) -> Result<Vec<u8>, AvatarFetchError> {
        let client = self.client.as_ref().map_err(|e| failed(e.clone()))?;
        let mut response = client
            .get(avatar_url_at(&self.base, owner))
            .header(header::ACCEPT, "image/png, image/jpeg, image/webp")
            .send()
            .await
            .map_err(|e| request_failed(&e))?;
        // The redirect policy already refused any other place; checked
        // again on the URL the body comes from.
        if !(self.allowed)(response.url()) {
            return Err(failed("redirected away from GitHub"));
        }
        if response.status() != StatusCode::OK {
            return Err(failed(format!("status {}", response.status().as_u16())));
        }
        check_type(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
        )?;
        let mut body = Capped::new(MAX_AVATAR_BYTES);
        body.expect(response.content_length())?;
        while let Some(chunk) = response.chunk().await.map_err(|e| request_failed(&e))? {
            body.push(&chunk)?;
        }
        body.finish()
    }
}

impl AvatarSource for GithubAvatars {
    fn fetch<'a>(
        &'a self,
        owner: &'a GithubOwner,
    ) -> BoxFuture<'a, Result<Vec<u8>, AvatarFetchError>> {
        Box::pin(async move {
            tokio::time::timeout(FETCH_TIMEOUT, self.get(owner))
                .await
                .unwrap_or_else(|_| Err(failed("timed out")))
        })
    }
}

fn failed(why: impl Into<String>) -> AvatarFetchError {
    AvatarFetchError::Failed(why.into())
}

/// A transport error without its URL.
fn request_failed(e: &reqwest::Error) -> AvatarFetchError {
    let what = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else if e.is_redirect() {
        "too many redirects"
    } else {
        "the request failed"
    };
    failed(what)
}

/// A declared type other than the three formats is refused. A missing one
/// is left to the bytes, which decide in every case.
fn check_type(content_type: Option<&str>) -> Result<(), AvatarFetchError> {
    let Some(value) = content_type else {
        return Ok(());
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(essence.as_str(), "image/png" | "image/jpeg" | "image/webp") {
        Ok(())
    } else {
        Err(AvatarFetchError::NotAnImage)
    }
}

/// A body read in chunks that keeps at most `limit` bytes.
#[derive(Debug)]
struct Capped {
    out: Vec<u8>,
    limit: usize,
}

impl Capped {
    fn new(limit: usize) -> Self {
        Self {
            out: Vec::new(),
            limit,
        }
    }

    /// A declared length over the limit is refused before any byte is read.
    fn expect(&mut self, length: Option<u64>) -> Result<(), AvatarFetchError> {
        match length.map(usize::try_from) {
            Some(Ok(n)) if n <= self.limit => {
                self.out.reserve_exact(n);
                Ok(())
            }
            Some(_) => Err(AvatarFetchError::TooLarge),
            None => Ok(()),
        }
    }

    /// A chunk that takes the body past the limit ends the read: a server
    /// that lies about the length or sends none is cut off here.
    fn push(&mut self, chunk: &[u8]) -> Result<(), AvatarFetchError> {
        if chunk.len() > self.limit - self.out.len() {
            return Err(AvatarFetchError::TooLarge);
        }
        self.out.extend_from_slice(chunk);
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, AvatarFetchError> {
        ImageKind::sniff(&self.out).ok_or(AvatarFetchError::NotAnImage)?;
        Ok(self.out)
    }
}

/// HTTPS with the OS's certificates, no proxy, no cookies, no referrer, and
/// the redirect rule above.
fn client() -> Result<Client, String> {
    finish(
        Client::builder()
            .tls_backend_preconfigured(tls()?)
            .https_only(true),
        redirect_allowed,
    )
}

/// rustls with ring and the platform verifier.
fn tls() -> Result<ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(BuilderVerifierExt::with_platform_verifier)
        .map_err(|e| format!("TLS: {e}"))?
        .with_no_client_auth())
}

/// The settings every avatar client shares; `allowed` says where a
/// redirect may go.
fn finish(builder: ClientBuilder, allowed: fn(&Url) -> bool) -> Result<Client, String> {
    builder
        .redirect(redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if allowed(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .referer(false)
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(FETCH_TIMEOUT)
        .user_agent("Tauminus")
        .build()
        .map_err(|e| format!("avatar client: {}", e.without_url()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn the_request_names_the_owner_and_nothing_else() {
        let owner = GithubOwner::parse("KKloudTarus").unwrap();
        assert_eq!(
            avatar_url(&owner),
            "https://github.com/kkloudtarus.png?size=64"
        );
        let parsed = url(&avatar_url(&owner));
        assert_eq!(parsed.host_str(), Some("github.com"));
        assert_eq!(parsed.path(), "/kkloudtarus.png");
    }

    #[test]
    fn only_https_redirects_to_github_and_its_avatar_host_are_followed() {
        for ok in [
            "https://avatars.githubusercontent.com/u/1?v=4&size=64",
            "https://github.com/octo.png?size=64",
        ] {
            assert!(redirect_allowed(&url(ok)), "{ok}");
        }
        for refused in [
            "http://avatars.githubusercontent.com/u/1",
            "https://avatars.githubusercontent.com:8443/u/1",
            "https://user@avatars.githubusercontent.com/u/1",
            "https://evil.example/u/1",
            "https://avatars.githubusercontent.com.evil.example/u/1",
            "https://127.0.0.1/u/1",
            "file:///etc/passwd",
            "data:image/png;base64,AAAA",
        ] {
            assert!(!redirect_allowed(&url(refused)), "{refused}");
        }
    }

    #[test]
    fn a_declared_type_other_than_the_three_formats_is_refused() {
        for ok in [
            None,
            Some("image/png"),
            Some("image/jpeg"),
            Some("IMAGE/WEBP; q=1"),
        ] {
            assert_eq!(check_type(ok), Ok(()), "{ok:?}");
        }
        for bad in ["image/gif", "image/svg+xml", "text/html", ""] {
            assert_eq!(check_type(Some(bad)), Err(AvatarFetchError::NotAnImage));
        }
    }

    #[test]
    fn the_size_cap_holds_while_streaming() {
        // A declared length over the cap is refused before reading.
        let mut body = Capped::new(MAX_AVATAR_BYTES);
        assert_eq!(
            body.expect(Some(MAX_AVATAR_BYTES as u64 + 1)),
            Err(AvatarFetchError::TooLarge)
        );
        // No length, or a lying one: the chunk that crosses the cap stops it.
        let mut body = Capped::new(MAX_AVATAR_BYTES);
        body.expect(Some(10)).unwrap();
        body.push(PNG).unwrap();
        let chunk = vec![0; 64 * 1024];
        let mut pushed = PNG.len();
        let refused = loop {
            match body.push(&chunk) {
                Ok(()) => pushed += chunk.len(),
                Err(e) => break e,
            }
        };
        assert_eq!(refused, AvatarFetchError::TooLarge);
        assert!(pushed <= MAX_AVATAR_BYTES);
        assert!(body.out.len() <= MAX_AVATAR_BYTES);
        // Exactly at the cap is fine.
        let mut body = Capped::new(16);
        body.push(PNG).unwrap();
        body.push(&[0; 8]).unwrap();
        assert_eq!(body.finish().unwrap().len(), 16);
    }

    #[test]
    fn a_body_must_be_under_512_kib() {
        const KIB_512: usize = 512 * 1024;
        // A declared length of exactly 512 KiB is refused; one byte less is read.
        let mut body = Capped::new(MAX_AVATAR_BYTES);
        assert_eq!(
            body.expect(Some(KIB_512 as u64)),
            Err(AvatarFetchError::TooLarge)
        );
        let mut body = Capped::new(MAX_AVATAR_BYTES);
        body.expect(Some(KIB_512 as u64 - 1)).unwrap();
        // Streamed without a length: 512 KiB minus 1 passes, the byte that
        // makes 512 KiB stops the read.
        let mut under = PNG.to_vec();
        under.resize(KIB_512 - 1, 0);
        body.push(&under).unwrap();
        assert_eq!(body.push(&[0]), Err(AvatarFetchError::TooLarge));
        assert_eq!(body.finish().unwrap().len(), KIB_512 - 1);
    }

    #[test]
    fn a_body_is_accepted_only_with_an_image_signature() {
        for (bytes, ok) in [
            (PNG.to_vec(), true),
            (vec![0xff, 0xd8, 0xff, 0xe0], true),
            (b"RIFF\0\0\0\0WEBPVP8 ".to_vec(), true),
            (b"GIF89a".to_vec(), false),
            (b"<html>".to_vec(), false),
            (Vec::new(), false),
        ] {
            let mut body = Capped::new(MAX_AVATAR_BYTES);
            body.push(&bytes).unwrap();
            assert_eq!(body.finish().is_ok(), ok);
        }
    }

    #[test]
    fn the_client_builds() {
        assert!(GithubAvatars::new().client.is_ok());
    }

    mod end_to_end {
        //! `get` against a local HTTP server. The TLS layer is the one part
        //! left out: a local HTTPS server would need a certificate the
        //! platform verifier trusts. Loopback by IP stands in for GitHub,
        //! and `localhost` for any other place.

        use std::sync::Mutex;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        use super::*;

        fn loopback_ip(url: &Url) -> bool {
            url.scheme() == "http" && url.host_str() == Some("127.0.0.1")
        }

        fn any_loopback(url: &Url) -> bool {
            url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
        }

        /// Serves each request by its path, and keeps the hosts it was asked
        /// on in `seen`.
        async fn serve(seen: &'static Mutex<Vec<String>>) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        let mut buf = [0; 1024];
                        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                            match stream.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => head.extend_from_slice(&buf[..n]),
                            }
                        }
                        let head = String::from_utf8_lossy(&head).to_lowercase();
                        let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                        let host = head
                            .lines()
                            .find_map(|l| l.strip_prefix("host: "))
                            .unwrap_or_default()
                            .to_owned();
                        seen.lock().unwrap().push(format!("{host}{path}"));
                        let name = path
                            .trim_start_matches('/')
                            .split('.')
                            .next()
                            .unwrap_or_default();
                        let png = "content-type: image/png\r\n";
                        let (head, body): (String, Vec<u8>) = match name {
                            "ok" => (format!("200 OK\r\n{png}content-length: 8"), PNG.to_vec()),
                            "missing" => ("404 Not Found\r\ncontent-length: 0".into(), Vec::new()),
                            "hop" => (
                                "302 Found\r\nlocation: /ok.png\r\ncontent-length: 0".into(),
                                Vec::new(),
                            ),
                            "away" => (
                                format!(
                                    "302 Found\r\nlocation: http://localhost:{port}/ok.png\r\ncontent-length: 0"
                                ),
                                Vec::new(),
                            ),
                            "astray" => (
                                format!(
                                    "302 Found\r\nlocation: http://localhost:{port}/missing.png\r\ncontent-length: 0"
                                ),
                                Vec::new(),
                            ),
                            "loop" => (
                                "302 Found\r\nlocation: /loop.png\r\ncontent-length: 0".into(),
                                Vec::new(),
                            ),
                            "html" => (
                                "200 OK\r\ncontent-type: text/html\r\ncontent-length: 6".into(),
                                b"<html>".to_vec(),
                            ),
                            "declared" => (
                                // Exactly 512 KiB: too large, as the cap is under it.
                                format!("200 OK\r\n{png}content-length: {}", 512 * 1024),
                                Vec::new(),
                            ),
                            "endless" => {
                                // No length: the body runs until the client hangs up.
                                let _ = stream
                                    .write_all(
                                        format!(
                                            "HTTP/1.1 200 OK\r\n{png}connection: close\r\n\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                let _ = stream.write_all(PNG).await;
                                let chunk = vec![0; 64 * 1024];
                                for _ in 0..64 {
                                    if stream.write_all(&chunk).await.is_err() {
                                        return;
                                    }
                                }
                                return;
                            }
                            _ => (
                                "500 Internal Server Error\r\ncontent-length: 0".into(),
                                Vec::new(),
                            ),
                        };
                        let _ = stream
                            .write_all(
                                format!("HTTP/1.1 {head}\r\nconnection: close\r\n\r\n").as_bytes(),
                            )
                            .await;
                        let _ = stream.write_all(&body).await;
                    });
                }
            });
            port
        }

        /// A source on the local server: redirects may go where `follows`
        /// says, and the body may come only from where `allowed` says.
        fn local(port: u16, follows: fn(&Url) -> bool, allowed: fn(&Url) -> bool) -> GithubAvatars {
            GithubAvatars {
                // The same client without `https_only`.
                client: finish(
                    Client::builder().tls_backend_preconfigured(tls().unwrap()),
                    follows,
                ),
                base: format!("http://127.0.0.1:{port}"),
                allowed,
            }
        }

        fn owner(name: &str) -> GithubOwner {
            GithubOwner::parse(name).unwrap()
        }

        #[tokio::test]
        async fn an_image_comes_back_and_a_redirect_on_the_forge_is_followed() {
            static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let port = serve(&SEEN).await;
            let source = local(port, loopback_ip, loopback_ip);
            assert_eq!(source.fetch(&owner("ok")).await.unwrap(), PNG);
            assert_eq!(source.fetch(&owner("hop")).await.unwrap(), PNG);
            let seen = SEEN.lock().unwrap().clone();
            assert_eq!(seen[0], format!("127.0.0.1:{port}/ok.png?size=64"));
            assert_eq!(seen.len(), 3);
        }

        #[tokio::test]
        async fn a_redirect_elsewhere_is_not_followed() {
            static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let port = serve(&SEEN).await;
            let source = local(port, loopback_ip, loopback_ip);
            assert_eq!(
                source.fetch(&owner("away")).await,
                Err(failed("status 302"))
            );
            assert!(
                SEEN.lock()
                    .unwrap()
                    .iter()
                    .all(|s| s.starts_with("127.0.0.1"))
            );
            assert_eq!(
                source.fetch(&owner("loop")).await,
                Err(failed("too many redirects"))
            );
        }

        #[tokio::test]
        async fn the_final_url_is_checked_before_the_status_and_the_body() {
            static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let port = serve(&SEEN).await;
            // A redirect policy that let localhost through: the second check
            // still refuses the image it served.
            let source = local(port, any_loopback, loopback_ip);
            assert_eq!(
                source.fetch(&owner("away")).await,
                Err(failed("redirected away from GitHub"))
            );
            // A 404 from elsewhere is reported as elsewhere: the place is
            // checked before the status.
            assert_eq!(
                source.fetch(&owner("astray")).await,
                Err(failed("redirected away from GitHub"))
            );
            assert!(
                SEEN.lock()
                    .unwrap()
                    .iter()
                    .any(|s| s.starts_with("localhost"))
            );
        }

        #[tokio::test]
        async fn a_status_type_or_size_out_of_bounds_is_refused() {
            static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let port = serve(&SEEN).await;
            let source = local(port, loopback_ip, loopback_ip);
            assert_eq!(
                source.fetch(&owner("missing")).await,
                Err(failed("status 404"))
            );
            assert_eq!(
                source.fetch(&owner("html")).await,
                Err(AvatarFetchError::NotAnImage)
            );
            assert_eq!(
                source.fetch(&owner("declared")).await,
                Err(AvatarFetchError::TooLarge)
            );
            // 4 MiB offered with no length: the read stops at the cap.
            assert_eq!(
                source.fetch(&owner("endless")).await,
                Err(AvatarFetchError::TooLarge)
            );
        }
    }
}
