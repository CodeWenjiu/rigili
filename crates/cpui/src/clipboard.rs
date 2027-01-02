rigili_macro::mod_prv!(wayland);

use std::{fmt::Display, sync::Arc};

use cpui::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use cpui::{Bitmap, ClipboardImage, CopyOutcome, Ui};
use tokio::sync::Semaphore;

use crate::request::Action;

#[derive(Clone, Copy, Hash)]
pub(crate) enum Text {
    Comment,
    Uid,
    VideoLink,
}

impl Text {
    pub(crate) fn copy(self, ui: &mut Ui<'_>, text: impl Display) {
        ui.copy_text_with_id(self, text);
    }
}

pub(crate) fn feedback(ui: &mut Ui<'_>) {
    if ui.input().copy_result.is_none() {
        return;
    }
    for (target, label) in [
        (Text::Comment, "评论"),
        (Text::Uid, " UID"),
        (Text::VideoLink, "视频链接"),
    ] {
        match ui.take_copy_result(target) {
            Some(CopyOutcome::Copied) => {
                ui.toast(format_args!("已复制{label}")).success();
            }
            Some(CopyOutcome::Unknown) => {
                ui.toast(format_args!("已请求复制{label}"));
            }
            Some(CopyOutcome::Failed) => {
                ui.toast("复制失败，请检查系统剪贴板").danger();
            }
            None => continue,
        }
        break;
    }
}

enum Picture {
    OfferGif(Arc<[u8]>, ClipboardImage),
    Gif,
    Png(ClipboardImage),
    StillFrame(ClipboardImage),
}

struct CopyRequest {
    bitmap: Bitmap,
    gif: Option<Arc<[u8]>>,
}

#[derive(Default)]
pub(crate) struct PictureCopy {
    current: Action<Result<Picture, &'static str>>,
    next: Option<CopyRequest>,
}

impl PictureCopy {
    #[cfg(test)]
    pub(crate) fn is_pending(&self) -> bool {
        self.current.is_pending()
    }

    pub(crate) fn start(&mut self, ui: &Ui<'_>, bitmap: Bitmap, gif: Option<Arc<[u8]>>) {
        if self.current.is_pending() {
            self.next = Some(CopyRequest { bitmap, gif });
            return;
        }
        let wayland = gif.is_some()
            && ui
                .display_handle()
                .is_ok_and(|display| matches!(display.as_raw(), RawDisplayHandle::Wayland(_)));
        self.current.start(ui, encode_picture(bitmap, gif, wayland));
    }

    pub(crate) fn poll(&mut self, ui: &mut Ui<'_>) {
        let Some(result) = self.current.poll() else {
            return;
        };
        if let Some(next) = self.next.take() {
            self.start(ui, next.bitmap, next.gif);
            return;
        }
        match result {
            Ok(Picture::OfferGif(gif, png)) => self.current.start(ui, offer_gif(gif, png)),
            Ok(Picture::Gif) => {
                ui.toast("已提供 GIF 和当前帧 PNG").success();
            }
            Ok(Picture::StillFrame(image)) => {
                ui.copy_image(image);
                ui.toast("无法提供 GIF，已请求复制当前帧 PNG");
            }
            Ok(Picture::Png(image)) => {
                ui.copy_image(image);
                ui.toast("已请求复制预览图");
            }
            Err(message) => {
                ui.toast(message).danger();
            }
        }
    }
}

async fn encode_picture(
    bitmap: Bitmap,
    gif: Option<Arc<[u8]>>,
    wayland: bool,
) -> Result<Picture, &'static str> {
    static IMAGE_WORKER: Semaphore = Semaphore::const_new(1);
    let permit = IMAGE_WORKER.acquire().await.map_err(|_| "图片复制失败")?;
    let png = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        ClipboardImage::from_bitmap(&bitmap)
    })
    .await
    .map_err(|_| "图片复制失败")?
    .ok_or("图片编码失败")?;
    let Some(gif) = gif else {
        return Ok(Picture::Png(png));
    };
    if !wayland {
        return Ok(Picture::StillFrame(png));
    }
    Ok(Picture::OfferGif(gif, png))
}

async fn offer_gif(gif: Arc<[u8]>, png: ClipboardImage) -> Result<Picture, &'static str> {
    let png = Arc::new(png);
    if wayland::offer(gif, png.clone()).await {
        Ok(Picture::Gif)
    } else {
        Ok(Picture::StillFrame(Arc::unwrap_or_clone(png)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn copying_another_picture_while_busy_writes_only_the_last_one() -> anyhow::Result<()> {
        #[derive(Default)]
        struct App {
            copy: PictureCopy,
            picture: Option<Bitmap>,
        }
        impl cpui::App for App {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.copy.poll(ui);
                if let Some(bitmap) = self.picture.take() {
                    self.copy.start(ui, bitmap, None);
                }
            }
        }

        let mut app = App::default();
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(320., 120., 1.)?;
        let last = [0, 0, 255, 255];
        for pixel in [[255, 0, 0, 255], [0, 255, 0, 255], last] {
            app.picture = Bitmap::from_rgba(1, 1, pixel.to_vec());
            assert!(ctx.frame(&mut screen, &mut app).clipboard_image.is_none());
            assert!(app.copy.is_pending());
        }
        let image = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
                if let Some(image) = ctx.frame(&mut screen, &mut app).clipboard_image {
                    break image;
                }
            }
        })
        .await?;
        assert_eq!(Bitmap::from_png(image.png())?.rgba(), last);
        assert!(!app.copy.is_pending());
        assert!(ctx.frame(&mut screen, &mut app).clipboard_image.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn without_wayland_the_gif_fallback_is_the_current_frame() -> anyhow::Result<()> {
        let bitmap = Bitmap::from_rgba(2, 1, vec![15, 25, 35, 255, 45, 55, 65, 255])
            .ok_or_else(|| anyhow::anyhow!("invalid bitmap"))?;
        let image = encode_picture(bitmap.clone(), Some(Arc::from(*b"GIF89a")), false)
            .await
            .map_err(anyhow::Error::msg)?;
        let Picture::StillFrame(frame) = image else {
            anyhow::bail!("expected current frame")
        };
        assert_eq!(Bitmap::from_png(frame.png())?.rgba(), bitmap.rgba());
        Ok(())
    }

    #[test]
    fn text_feedback_survives_the_copy_source_closing() -> anyhow::Result<()> {
        struct App(Option<Text>);
        impl cpui::App for App {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                feedback(ui);
                assert!(ui.input().copy_result.is_none());
                if let Some(target) = self.0.take() {
                    target.copy(ui, "fixture");
                }
            }
        }
        let mut screen = cpui::Offscreen::new(480., 320., 1.)?;
        for (target, outcome, message) in [
            (Text::Uid, CopyOutcome::Copied, "已复制 UID"),
            (Text::VideoLink, CopyOutcome::Unknown, "已请求复制视频链接"),
            (
                Text::Comment,
                CopyOutcome::Failed,
                "复制失败，请检查系统剪贴板",
            ),
        ] {
            let mut ctx = cpui::Context::new(cpui::Theme {
                motion: 0.,
                ..crate::theme()
            });
            let mut app = App(Some(target));
            let output = ctx.frame(&mut screen, &mut app);
            assert_eq!(output.clipboard.as_deref(), Some("fixture"));
            let id = output
                .copy_id
                .ok_or_else(|| anyhow::anyhow!("missing copy id"))?;
            ctx.input.copy_result = Some((id, outcome));
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            assert!(
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some(message)),
                "{message}"
            );
        }
        Ok(())
    }
}
