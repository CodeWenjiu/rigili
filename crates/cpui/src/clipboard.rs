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
    Gif,
    Png(ClipboardImage),
    StillFrame(ClipboardImage),
}

#[derive(Default)]
pub(crate) struct PictureCopy(Action<Result<Picture, &'static str>>);

impl PictureCopy {
    #[cfg(test)]
    pub(crate) fn is_pending(&self) -> bool {
        self.0.is_pending()
    }

    pub(crate) fn start(&mut self, ui: &Ui<'_>, bitmap: Bitmap, gif: Option<Arc<[u8]>>) {
        let wayland = gif.is_some()
            && ui
                .display_handle()
                .is_ok_and(|display| matches!(display.as_raw(), RawDisplayHandle::Wayland(_)));
        self.0.start(ui, copy_picture(bitmap, gif, wayland));
    }

    pub(crate) fn poll(&mut self, ui: &mut Ui<'_>) {
        match self.0.poll() {
            Some(Ok(Picture::Gif)) => {
                ui.toast("已提供 GIF 和当前帧 PNG").success();
            }
            Some(Ok(Picture::StillFrame(image))) => {
                ui.copy_image(image);
                ui.toast("无法提供 GIF，已请求复制当前帧 PNG");
            }
            Some(Ok(Picture::Png(image))) => {
                ui.copy_image(image);
                ui.toast("已请求复制预览图");
            }
            Some(Err(message)) => {
                ui.toast(message).danger();
            }
            None => {}
        }
    }
}

async fn copy_picture(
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

    #[tokio::test]
    async fn without_wayland_the_gif_fallback_is_the_current_frame() -> anyhow::Result<()> {
        let bitmap = Bitmap::from_rgba(2, 1, vec![15, 25, 35, 255, 45, 55, 65, 255])
            .ok_or_else(|| anyhow::anyhow!("invalid bitmap"))?;
        let image = copy_picture(bitmap.clone(), Some(Arc::from(*b"GIF89a")), false)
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
