// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The forge a Git remote lives on, and the owner avatar rules (spec 7.4,
//! EPIC decision D13).
//!
//! A remote is read in the three forms Git writes: a URL
//! (`https://github.com/owner/repo.git`, `ssh://git@github.com/owner/repo`),
//! and the scp-like `git@github.com:owner/repo.git`. Only a GitHub remote
//! yields an owner, and the owner must be a valid GitHub login, so it can
//! never carry a path, a query or another host into the avatar request.
//! Parsing is O(n) in the remote's length, at most [`MAX_REMOTE`] bytes.
//!
//! An avatar is kept only when it decodes: [`AvatarImage::check`] reads the
//! headers, refuses a side over [`MAX_AVATAR_SIDE`] before any pixel buffer
//! is allocated, then decodes every pixel. That is O(n + w h) time for n
//! bytes, at most 512 KiB, and w by h pixels, at most 1024 by 1024, and
//! O(w h) memory, at most 8 MiB for 16 bit RGBA, dropped when the check
//! returns.

use std::fmt;
use std::io::Cursor;

use data_encoding::BASE64;

/// The longest remote read. A longer one names no forge.
pub const MAX_REMOTE: usize = 2048;
/// The longest GitHub login.
pub const MAX_OWNER: usize = 39;
/// The largest avatar image kept: one byte under 512 KiB, as issue #121
/// sets images under 512 KiB.
pub const MAX_AVATAR_BYTES: usize = 512 * 1024 - 1;
/// The widest and tallest avatar decoded, in pixels. The backend asks for
/// 64; a larger image only costs memory while it is checked.
pub const MAX_AVATAR_SIDE: u32 = 1024;
/// The decoded pixels of the largest avatar: 1024 by 1024 at 8 bytes, 16
/// bit RGBA.
const MAX_AVATAR_PIXEL_BYTES: usize = 8 * 1024 * 1024;
/// How long a fetched avatar is used before it is fetched again: 7 days.
pub const AVATAR_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// How long a failed fetch is remembered before it is tried again: 1 hour.
pub const FAILED_LIFETIME_MS: u64 = 60 * 60 * 1000;

/// A GitHub login: ASCII letters, digits and single hyphens, 1 to 39
/// characters, no hyphen first or last. Kept in lower case, as GitHub
/// matches logins without case, so one owner is one key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GithubOwner(String);

impl GithubOwner {
    /// `None` for anything that is not a valid login.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let valid = !bytes.is_empty()
            && bytes.len() <= MAX_OWNER
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
            && bytes.first() != Some(&b'-')
            && bytes.last() != Some(&b'-')
            && !text.contains("--");
        valid.then(|| Self(text.to_ascii_lowercase()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GithubOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The forge a remote is on, when it is one the tree has a mark for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forge {
    GitHub(GithubOwner),
    GitLab,
    Bitbucket,
}

impl Forge {
    /// The forge of a Git remote, or `None` for another host, a local path
    /// or text that is not a remote. A GitHub remote whose owner is not a
    /// valid login names no forge either.
    #[must_use]
    pub fn of_remote(remote: &str) -> Option<Self> {
        let (host, path) = split_remote(remote)?;
        let host = host.to_ascii_lowercase();
        let mut segments = path.trim_start_matches('/').split('/');
        let owner = segments.next().filter(|s| !s.is_empty())?;
        let repo = segments.next().filter(|s| !s.is_empty())?;
        if repo.trim_end_matches(".git").is_empty() {
            return None;
        }
        match host.as_str() {
            "github.com" | "www.github.com" | "ssh.github.com" => {
                // owner/repo only: a deeper path is not a repository URL.
                if segments.any(|s| !s.is_empty()) {
                    return None;
                }
                GithubOwner::parse(owner).map(Self::GitHub)
            }
            "bitbucket.org" => Some(Self::Bitbucket),
            // GitLab.com and self-hosted GitLab, which is usually gitlab.<domain>.
            h if h == "gitlab.com" || h.starts_with("gitlab.") => Some(Self::GitLab),
            _ => None,
        }
    }

    /// The GitHub owner, for a GitHub remote.
    #[must_use]
    pub fn github_owner(&self) -> Option<&GithubOwner> {
        match self {
            Self::GitHub(owner) => Some(owner),
            _ => None,
        }
    }
}

/// The host and the path of a remote, without scheme, user, port, query or
/// fragment.
fn split_remote(remote: &str) -> Option<(&str, &str)> {
    let remote = remote.trim();
    if remote.is_empty() || remote.len() > MAX_REMOTE || remote.chars().any(char::is_control) {
        return None;
    }
    if let Some((scheme, rest)) = remote.split_once("://") {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "https" | "http" | "ssh" | "git" | "git+ssh" | "ssh+git"
        ) {
            return None;
        }
        let end = rest.find(['?', '#']).unwrap_or(rest.len());
        let rest = &rest[..end];
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = match host_port.rsplit_once(':') {
            Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
            Some(_) => return None,
            None => host_port,
        };
        return valid_host(host).then_some((host, path));
    }
    // scp-like: [user@]host:path. Git reads it so only when no slash comes
    // before the first colon; otherwise the text is a local path.
    let colon = remote.find(':')?;
    if remote[..colon].contains('/') {
        return None;
    }
    let (authority, path) = (&remote[..colon], &remote[colon + 1..]);
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    valid_host(host).then_some((host, path))
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// An image format the tree shows, told by the file's first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    Webp,
}

impl ImageKind {
    /// The format whose signature `bytes` start with. A GIF, an SVG, HTML
    /// or anything else is `None`.
    #[must_use]
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            Some(Self::Jpeg)
        } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Some(Self::Webp)
        } else {
            None
        }
    }

    #[must_use]
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }
}

/// An avatar image that passed the checks: PNG, JPEG or WebP by its bytes,
/// under 512 KiB, at most [`MAX_AVATAR_BYTES`], and decodable as that
/// format with sides of 1 to [`MAX_AVATAR_SIDE`] pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarImage {
    kind: ImageKind,
    bytes: Vec<u8>,
}

impl AvatarImage {
    /// `None` when the bytes are too large, not one of the three formats,
    /// or do not decode: a signature with nothing after it, a truncated or
    /// corrupt body, or a side over [`MAX_AVATAR_SIDE`]. A webview shows a
    /// broken image for those, so they count as a failed fetch.
    #[must_use]
    pub fn check(bytes: Vec<u8>) -> Option<Self> {
        if bytes.len() > MAX_AVATAR_BYTES {
            return None;
        }
        let kind = ImageKind::sniff(&bytes)?;
        decodes(kind, &bytes).then_some(Self { kind, bytes })
    }

    #[must_use]
    pub fn kind(&self) -> ImageKind {
        self.kind
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The image as a `data:` URL, which the webview's CSP allows for
    /// images. O(n) in the image size.
    #[must_use]
    pub fn data_url(&self) -> String {
        format!(
            "data:{};base64,{}",
            self.kind.mime(),
            BASE64.encode(&self.bytes)
        )
    }
}

/// Whether `bytes` decode as `kind` with sides of 1 to [`MAX_AVATAR_SIDE`].
/// The sides are read from the headers before the pixel buffer exists.
fn decodes(kind: ImageKind, bytes: &[u8]) -> bool {
    match kind {
        ImageKind::Png => decodes_png(bytes),
        ImageKind::Jpeg => decodes_jpeg(bytes),
        ImageKind::Webp => decodes_webp(bytes),
    }
}

fn side_ok(width: u32, height: u32) -> bool {
    (1..=MAX_AVATAR_SIDE).contains(&width) && (1..=MAX_AVATAR_SIDE).contains(&height)
}

fn pixel_buffer(size: Option<usize>) -> Option<Vec<u8>> {
    size.filter(|n| *n <= MAX_AVATAR_PIXEL_BYTES)
        .map(|n| vec![0; n])
}

fn decodes_png(bytes: &[u8]) -> bool {
    let limits = png::Limits {
        bytes: MAX_AVATAR_PIXEL_BYTES,
    };
    let Ok(mut reader) = png::Decoder::new_with_limits(Cursor::new(bytes), limits).read_info()
    else {
        return false;
    };
    let info = reader.info();
    if !side_ok(info.width, info.height) {
        return false;
    }
    let Some(mut pixels) = pixel_buffer(reader.output_buffer_size()) else {
        return false;
    };
    // The first frame is the one a webview draws.
    reader.next_frame(&mut pixels).is_ok()
}

fn decodes_jpeg(bytes: &[u8]) -> bool {
    let side = MAX_AVATAR_SIDE as usize;
    let options = zune_jpeg::zune_core::options::DecoderOptions::default()
        .set_max_width(side)
        .set_max_height(side)
        .set_strict_mode(true);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(bytes), options);
    if decoder.decode_headers().is_err() {
        return false;
    }
    let Some((width, height)) = decoder.dimensions() else {
        return false;
    };
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return false;
    };
    if !side_ok(width, height) {
        return false;
    }
    let Some(mut pixels) = pixel_buffer(decoder.output_buffer_size()) else {
        return false;
    };
    decoder.decode_into(&mut pixels).is_ok()
}

fn decodes_webp(bytes: &[u8]) -> bool {
    let Ok(mut decoder) = image_webp::WebPDecoder::new(Cursor::new(bytes)) else {
        return false;
    };
    let (width, height) = decoder.dimensions();
    if !side_ok(width, height) {
        return false;
    }
    let Some(mut pixels) = pixel_buffer(decoder.output_buffer_size()) else {
        return false;
    };
    // The first frame of an animation is the one checked.
    decoder.read_image(&mut pixels).is_ok()
}

/// Whether a cache entry written at `fetched_ms` still holds at `now_ms`:
/// 7 days for an image, 1 hour for a failure. A clock that went back before
/// the entry makes it stale, so a wrong clock cannot pin an entry.
#[must_use]
pub fn avatar_fresh(fetched_ms: u64, now_ms: u64, succeeded: bool) -> bool {
    let lifetime = if succeeded {
        AVATAR_LIFETIME_MS
    } else {
        FAILED_LIFETIME_MS
    };
    now_ms >= fetched_ms && now_ms - fetched_ms < lifetime
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(remote: &str) -> Option<String> {
        Forge::of_remote(remote).and_then(|f| f.github_owner().map(|o| o.as_str().to_owned()))
    }

    #[test]
    fn a_github_remote_yields_its_owner_in_every_form_git_writes() {
        for remote in [
            "https://github.com/KKloudTarus/tauminus.git",
            "https://github.com/KKloudTarus/tauminus",
            "https://github.com/KKloudTarus/tauminus/",
            "http://github.com/KKloudTarus/tauminus",
            "https://user:token@github.com/KKloudTarus/tauminus.git",
            "https://github.com:443/KKloudTarus/tauminus",
            "ssh://git@github.com/KKloudTarus/tauminus.git",
            "ssh://git@github.com:22/KKloudTarus/tauminus.git",
            "ssh://git@ssh.github.com:443/KKloudTarus/tauminus.git",
            "git://github.com/KKloudTarus/tauminus",
            "git@github.com:KKloudTarus/tauminus.git",
            "git@github.com:KKloudTarus/tauminus",
            "github.com:KKloudTarus/tauminus",
            "git@GitHub.com:KKloudTarus/tauminus.git",
            "  git@github.com:KKloudTarus/tauminus.git\n",
        ] {
            assert_eq!(owner(remote).as_deref(), Some("kkloudtarus"), "{remote}");
        }
    }

    #[test]
    fn other_forges_and_other_text_yield_no_owner() {
        for (remote, forge) in [
            ("git@gitlab.com:team/app.git", Some(Forge::GitLab)),
            (
                "https://gitlab.internal.example/team/app",
                Some(Forge::GitLab),
            ),
            ("https://bitbucket.org/team/app.git", Some(Forge::Bitbucket)),
            ("https://git.example.com/team/app", None),
            ("https://github.com.evil.example/owner/repo", None),
            ("https://evil.example/github.com/owner/repo", None),
            ("/home/me/repos/app", None),
            ("./github.com:owner/repo", None),
            ("file:///srv/github.com/owner/repo", None),
            ("", None),
            ("github.com", None),
            ("https://github.com/owner", None),
            ("https://github.com/owner/", None),
            ("https://github.com/owner/.git", None),
        ] {
            assert_eq!(Forge::of_remote(remote), forge, "{remote}");
            assert_eq!(owner(remote), None, "{remote}");
        }
    }

    #[test]
    fn an_owner_that_is_not_a_github_login_never_reaches_a_request() {
        for remote in [
            "https://github.com/../repo",
            "https://github.com/%2e%2e/repo",
            "https://github.com/-owner/repo",
            "https://github.com/owner-/repo",
            "https://github.com/ow--ner/repo",
            "https://github.com/own.er/repo",
            "https://github.com/own_er/repo",
            "git@github.com:owner/repo/extra",
            "git@github.com:own?er/repo",
            "git@github.com:own er/repo",
            "git@github.com:ówner/repo",
            &format!("git@github.com:{}/repo", "a".repeat(40)),
            &format!("https://github.com/{}", "a/".repeat(MAX_REMOTE)),
        ] {
            assert_eq!(Forge::of_remote(remote), None, "{remote}");
        }
        assert!(GithubOwner::parse(&"a".repeat(39)).is_some());
        assert!(GithubOwner::parse("a-b-c").is_some());
        assert!(GithubOwner::parse("x/y").is_none());
    }

    /// A 1 by 1 grey PNG.
    const PNG_1PX: &[u8] = b"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR42mNoAAAAggCB2kUIOwAAAABJRU5ErkJggg==";
    /// A 2 by 2 JPEG.
    const JPEG_2PX: &[u8] = b"/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDABALDA4MChAODQ4SERATGCgaGBYWGDEjJR0oOjM9PDkzODdASFxOQERXRTc4UG1RV19iZ2hnPk1xeXBkeFxlZ2P/2wBDARESEhgVGC8aGi9jQjhCY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2P/wAARCAACAAIDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAT/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFQEBAQAAAAAAAAAAAAAAAAAABQb/xAAUEQEAAAAAAAAAAAAAAAAAAAAA/9oADAMBAAIRAxEAPwCAAaon/9k=";
    /// A 1024 by 1 JPEG, and the same image 1025 wide.
    const JPEG_1024: &[u8] = b"/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDABALDA4MChAODQ4SERATGCgaGBYWGDEjJR0oOjM9PDkzODdASFxOQERXRTc4UG1RV19iZ2hnPk1xeXBkeFxlZ2P/2wBDARESEhgVGC8aGi9jQjhCY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2P/wAARCAABBAADASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAT/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFgEBAQEAAAAAAAAAAAAAAAAAAAUG/8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAwDAQACEQMRAD8AgATWiAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAf/9k=";
    const JPEG_1025: &[u8] = b"/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDABALDA4MChAODQ4SERATGCgaGBYWGDEjJR0oOjM9PDkzODdASFxOQERXRTc4UG1RV19iZ2hnPk1xeXBkeFxlZ2P/2wBDARESEhgVGC8aGi9jQjhCY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2P/wAARCAABBAEDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAT/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFgEBAQEAAAAAAAAAAAAAAAAAAAUG/8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAwDAQACEQMRAD8AgATWiAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAf/Z";
    /// A 2 by 2 lossy WebP and a lossless one.
    const WEBP_LOSSY: &[u8] =
        b"UklGRjYAAABXRUJQVlA4ICoAAACQAQCdASoCAAIAAsBMJaACdLoAA5gA/ug4v43m81s4//ln/vk98nCAAAA=";
    const WEBP_LOSSLESS: &[u8] = b"UklGRh4AAABXRUJQVlA4TBEAAAAvAUAAAAdQniLXo/+BiOh/AAA=";

    fn b64(text: &[u8]) -> Vec<u8> {
        BASE64.decode(text).unwrap()
    }

    /// A grey 8 bit PNG of `width` by `height`.
    fn png_of(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![128; (width * height) as usize])
            .unwrap();
        writer.finish().unwrap();
        out
    }

    /// A lossless grey WebP of `width` by `height`.
    fn webp_of(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image_webp::WebPEncoder::new(&mut out)
            .encode(
                &vec![128; (width * height) as usize],
                width,
                height,
                image_webp::ColorType::L8,
            )
            .unwrap();
        out
    }

    fn passes(bytes: &[u8]) -> bool {
        AvatarImage::check(bytes.to_vec()).is_some()
    }

    #[test]
    fn only_png_jpeg_and_webp_under_512_kib_pass() {
        let png = b64(PNG_1PX);
        assert_eq!(
            AvatarImage::check(png.clone()).unwrap().kind(),
            ImageKind::Png
        );
        assert_eq!(
            AvatarImage::check(b64(JPEG_2PX)).unwrap().kind(),
            ImageKind::Jpeg
        );
        for webp in [WEBP_LOSSY, WEBP_LOSSLESS] {
            assert_eq!(
                AvatarImage::check(b64(webp)).unwrap().kind(),
                ImageKind::Webp
            );
        }
        for bad in [
            b"GIF89a....".to_vec(),
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            b"<!doctype html>".to_vec(),
            b"RIFF\0\0\0\0WAVE".to_vec(),
            Vec::new(),
        ] {
            assert!(AvatarImage::check(bad).is_none());
        }
        // Under 512 KiB: a decodable PNG padded after its end to one byte
        // less passes, exactly 512 KiB does not.
        let mut big = png;
        big.resize(512 * 1024 - 1, 0);
        assert!(AvatarImage::check(big.clone()).is_some());
        big.push(0);
        assert_eq!(big.len(), 512 * 1024);
        assert!(AvatarImage::check(big).is_none());
    }

    #[test]
    fn a_signature_alone_or_a_damaged_body_does_not_pass() {
        // Each format's signature with nothing after it.
        for signature in [
            &b"\x89PNG\r\n\x1a\n"[..],
            &[0xff, 0xd8, 0xff, 0xe0, 0, 0],
            b"RIFF\0\0\0\0WEBPVP8 ",
            b"RIFF\0\0\0\0WEBPVP8L",
        ] {
            assert!(ImageKind::sniff(signature).is_some());
            assert!(!passes(signature), "{signature:?}");
        }
        for image in [
            b64(PNG_1PX),
            b64(JPEG_2PX),
            b64(WEBP_LOSSY),
            b64(WEBP_LOSSLESS),
        ] {
            assert!(passes(&image));
            // Cut before the image data ends.
            let cut = image.len() - 13;
            assert!(!passes(&image[..cut]), "{:?} cut", ImageKind::sniff(&image));
        }
        // A flipped bit in the PNG's compressed pixels breaks its checksum.
        let mut png = b64(PNG_1PX);
        png[45] ^= 1;
        assert!(!passes(&png));
    }

    #[test]
    fn a_side_over_1024_pixels_does_not_pass() {
        assert!(passes(&png_of(MAX_AVATAR_SIDE, 1)));
        assert!(passes(&png_of(1, MAX_AVATAR_SIDE)));
        assert!(!passes(&png_of(MAX_AVATAR_SIDE + 1, 1)));
        assert!(!passes(&png_of(1, MAX_AVATAR_SIDE + 1)));
        assert!(passes(&webp_of(MAX_AVATAR_SIDE, 1)));
        assert!(!passes(&webp_of(MAX_AVATAR_SIDE + 1, 1)));
        assert!(!passes(&webp_of(1, MAX_AVATAR_SIDE + 1)));
        assert!(passes(&b64(JPEG_1024)));
        assert!(!passes(&b64(JPEG_1025)));
        // The largest square fits the pixel budget.
        assert!(passes(&png_of(MAX_AVATAR_SIDE, MAX_AVATAR_SIDE)));
    }

    #[test]
    fn a_data_url_names_the_sniffed_type() {
        let image = AvatarImage::check(b64(PNG_1PX)).unwrap();
        assert_eq!(
            image.data_url(),
            format!(
                "data:image/png;base64,{}",
                std::str::from_utf8(PNG_1PX).unwrap()
            )
        );
    }

    #[test]
    fn images_last_7_days_and_failures_1_hour() {
        let t = 1_000_000;
        assert!(avatar_fresh(t, t, true));
        assert!(avatar_fresh(t, t + AVATAR_LIFETIME_MS - 1, true));
        assert!(!avatar_fresh(t, t + AVATAR_LIFETIME_MS, true));
        assert!(avatar_fresh(t, t + FAILED_LIFETIME_MS - 1, false));
        assert!(!avatar_fresh(t, t + FAILED_LIFETIME_MS, false));
        // A clock set back makes the entry stale.
        assert!(!avatar_fresh(t, t - 1, true));
    }
}
