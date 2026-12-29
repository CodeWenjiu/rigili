use std::fmt::Write;

/// Normalizes a protocol-relative Bilibili URL to an absolute https URL.
pub fn normalize_url(url: &str) -> String {
    match url.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_owned(),
    }
}

/// Builds the HTTPS URL of the original CDN image without resize parameters.
pub fn original_image(url: &str) -> String {
    let (prefix, rest) = image_parts(url.trim());
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    format!("{prefix}{path}")
}

/// Builds a 16:9 thumbnail URL for a Bilibili cover image.
pub fn thumbnail(url: &str, width: u32) -> String {
    cropped(url, width, width * 9 / 16, "jpg")
}

/// Builds a square avatar URL for a Bilibili profile image.
pub fn avatar(url: &str, size: u32) -> String {
    square(url, size)
}

/// Requests a square JPEG avatar for clients that cannot decode extended WebP.
pub fn avatar_jpeg(url: &str, size: u32) -> String {
    cropped(url, size, size, "jpg")
}

/// Builds a square, center-cropped URL for an arbitrary Bilibili image.
pub fn square(url: &str, size: u32) -> String {
    cropped(url, size, size, "webp")
}

fn cropped(url: &str, width: u32, height: u32, format: &str) -> String {
    let (prefix, rest) = image_parts(url);
    let mut out = String::with_capacity(prefix.len() + rest.len() + 24);
    out.push_str(prefix);
    out.push_str(rest);
    let _ = write!(out, "@{width}w_{height}h_1c.{format}");
    out
}

/// Builds a width-only URL that keeps the image's aspect ratio.
pub fn scaled(url: &str, width: u32) -> String {
    resized(url, width, "webp")
}

/// Builds a width-only PNG URL that keeps the image's aspect ratio.
pub fn scaled_png(url: &str, width: u32) -> String {
    resized(url, width, "png")
}

/// Builds a width-only GIF URL that keeps every animation frame.
pub fn scaled_gif(url: &str, width: u32) -> String {
    resized(url, width, "gif")
}

fn resized(url: &str, width: u32, format: &str) -> String {
    let (prefix, rest) = image_parts(url);
    let mut out = String::with_capacity(prefix.len() + rest.len() + 24);
    out.push_str(prefix);
    out.push_str(rest);
    let _ = write!(out, "@{width}w.{format}");
    out
}

/// Builds an exact-size URL for a storyboard sheet.
///
/// Sheets are decoded as full RGBA textures, so asking the CDN to scale one
/// down keeps both the decoded image and its GPU copy small.
pub fn sprite(url: &str, width: u32, height: u32) -> String {
    let (prefix, rest) = image_parts(url);
    let mut out = String::with_capacity(prefix.len() + rest.len() + 24);
    out.push_str(prefix);
    out.push_str(rest);
    let _ = write!(out, "@{width}w_{height}h.webp");
    out
}

/// Builds a width-only URL for wide images such as space banners.
pub fn banner(url: &str, width: u32) -> String {
    scaled(url, width)
}

/// Requests a width-only JPEG without cropping the space banner to a video thumbnail.
pub fn banner_jpeg(url: &str, width: u32) -> String {
    resized(url, width, "jpg")
}

/// Builds a resized WebP URL for static Bilibili emotes while leaving animated
/// GIFs and third-party hosts untouched.
pub fn emote(url: &str, size: u32) -> String {
    let normalized = normalize_url(url);
    let (_, rest) = image_parts(&normalized);
    let path = rest.split('?').next().unwrap_or(rest);
    if path.len() >= 4 && path[path.len() - 4..].eq_ignore_ascii_case(".gif") {
        return normalized;
    }
    let host = path.split('/').next().unwrap_or("");
    if rest.starts_with("bfs/") || host == "hdslb.com" || host.ends_with(".hdslb.com") {
        scaled(&normalized, size)
    } else {
        normalized
    }
}

fn image_parts(url: &str) -> (&'static str, &str) {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .or_else(|| url.strip_prefix("//"))
        .unwrap_or(url);
    let rest = rest.split('@').next().unwrap_or(rest);
    let prefix = if rest.starts_with("bfs/") {
        "https://i0.hdslb.com/"
    } else {
        "https://"
    };
    (prefix, rest)
}

#[cfg(test)]
mod tests {
    use super::{
        avatar, avatar_jpeg, banner, banner_jpeg, emote, normalize_url, original_image, scaled,
        scaled_gif, scaled_png, sprite, square, thumbnail,
    };

    #[test]
    fn original_images_share_a_url_across_cdn_transformations() {
        let expected = "https://i0.hdslb.com/bfs/new_dyn/a.jpg";
        for src in [
            expected,
            "bfs/new_dyn/a.jpg@240w.png",
            " //i0.hdslb.com/bfs/new_dyn/a.jpg?size=120#image ",
            "http://i0.hdslb.com/bfs/new_dyn/a.jpg#image",
            "https://i0.hdslb.com/bfs/new_dyn/a.jpg@480w_1c.webp?size=480",
        ] {
            assert_eq!(original_image(src), expected);
        }
        assert_eq!(
            original_image("//i2.hdslb.com/bfs/new_dyn/a.png@64w.jpg"),
            "https://i2.hdslb.com/bfs/new_dyn/a.png"
        );
    }

    #[test]
    fn builds_feed_and_banner_urls() {
        assert_eq!(
            banner_jpeg("bfs/space/banner.png@640w.webp", 1280),
            "https://i0.hdslb.com/bfs/space/banner.png@1280w.jpg"
        );
        assert_eq!(
            normalize_url("//i0.hdslb.com/bfs/archive/a.jpg"),
            "https://i0.hdslb.com/bfs/archive/a.jpg"
        );
        assert_eq!(
            normalize_url("https://i0.hdslb.com/bfs/archive/a.jpg"),
            "https://i0.hdslb.com/bfs/archive/a.jpg"
        );
        assert_eq!(normalize_url(""), "");

        assert_eq!(
            thumbnail("http://i0.hdslb.com/cover.jpg", 480),
            "https://i0.hdslb.com/cover.jpg@480w_270h_1c.jpg"
        );
        assert_eq!(
            thumbnail("https://i0.hdslb.com/cover.jpg@320w_200h_1c.webp", 720),
            "https://i0.hdslb.com/cover.jpg@720w_405h_1c.jpg"
        );

        assert_eq!(
            banner("http://i0.hdslb.com/banner.jpg", 1280),
            "https://i0.hdslb.com/banner.jpg@1280w.webp"
        );
        assert_eq!(
            banner("bfs/space/banner.png", 1280),
            "https://i0.hdslb.com/bfs/space/banner.png@1280w.webp"
        );
        assert_eq!(
            banner("//i1.hdslb.com/bfs/space/banner.png", 1280),
            "https://i1.hdslb.com/bfs/space/banner.png@1280w.webp"
        );
    }

    #[test]
    fn builds_square_and_scaled_urls() {
        assert_eq!(
            avatar("http://i0.hdslb.com/bfs/face/a.jpg", 64),
            "https://i0.hdslb.com/bfs/face/a.jpg@64w_64h_1c.webp"
        );
        assert_eq!(
            avatar("//i1.hdslb.com/bfs/face/a.jpg", 96),
            "https://i1.hdslb.com/bfs/face/a.jpg@96w_96h_1c.webp"
        );
        assert_eq!(
            avatar_jpeg("//i1.hdslb.com/bfs/face/a.png@64w_64h_1c.webp", 160),
            "https://i1.hdslb.com/bfs/face/a.png@160w_160h_1c.jpg"
        );

        assert_eq!(
            sprite("//bimp.hdslb.com/videoshotpvhdboss/a-0001.jpg", 3200, 1800),
            "https://bimp.hdslb.com/videoshotpvhdboss/a-0001.jpg@3200w_1800h.webp"
        );
        assert_eq!(
            sprite(
                "https://bimp.hdslb.com/videoshotpvhdboss/a-0001.jpg@4800w_2700h.webp",
                3200,
                1800
            ),
            "https://bimp.hdslb.com/videoshotpvhdboss/a-0001.jpg@3200w_1800h.webp"
        );

        assert_eq!(
            square("//i0.hdslb.com/bfs/new_dyn/a.png", 192),
            "https://i0.hdslb.com/bfs/new_dyn/a.png@192w_192h_1c.webp"
        );
        assert_eq!(
            scaled("http://i0.hdslb.com/bfs/new_dyn/a.png", 1280),
            "https://i0.hdslb.com/bfs/new_dyn/a.png@1280w.webp"
        );
        assert_eq!(
            scaled("//i0.hdslb.com/bfs/new_dyn/a.png@320w_1c.webp", 1280),
            "https://i0.hdslb.com/bfs/new_dyn/a.png@1280w.webp"
        );
        assert_eq!(
            scaled_png("//i0.hdslb.com/bfs/new_dyn/a.png@320w_1c.webp", 800),
            "https://i0.hdslb.com/bfs/new_dyn/a.png@800w.png"
        );
        assert_eq!(
            scaled_gif("//i0.hdslb.com/bfs/new_dyn/a.gif@160w.webp", 800),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif@800w.gif"
        );
        assert_eq!(
            emote("//i0.hdslb.com/bfs/emote/doge.png", 64),
            "https://i0.hdslb.com/bfs/emote/doge.png@64w.webp"
        );
        assert_eq!(
            emote("https://i0.hdslb.com/bfs/emote/wave.gif", 64),
            "https://i0.hdslb.com/bfs/emote/wave.gif"
        );
        assert_eq!(
            emote("https://example.com/custom.png", 64),
            "https://example.com/custom.png"
        );
    }
}
