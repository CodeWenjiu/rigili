use std::{
    io::Cursor,
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{Bitmap, Ui, Window};
use gif::{DecodeOptions, DisposalMethod, Repeat};
use tokio::sync::Semaphore;

use super::{
    Kind, PICTURE_TILE_EDGE, Picture, PictureRequest, picture_decode_limits, picture_thumbnail,
    widescreen_bitmap,
};
use crate::request::Action;

static DECODE: Semaphore = Semaphore::const_new(1);

pub(super) struct Frame {
    pub bitmap: Bitmap,
    pub full: Option<Picture>,
    pub next: Option<Box<Decoder>>,
}

pub(super) struct Animation {
    pub window: Window,
    pub visible: bool,
    pub(super) source: Arc<[u8]>,
    deadline: Instant,
    next: Option<Box<Decoder>>,
    decoding: Action<Option<Frame>>,
}

impl Animation {
    pub fn new(window: Window, next: Box<Decoder>, now: Instant) -> Self {
        Self {
            window,
            visible: false,
            source: next.data.clone(),
            deadline: now + next.delay,
            next: Some(next),
            decoding: Action::default(),
        }
    }

    pub fn schedule(&mut self, ui: &Ui<'_>) {
        self.visible = false;
        let Some(next) = self.next.take() else {
            return;
        };
        self.start(ui, move || next.advance());
    }

    pub fn replay_if_finished(&mut self, ui: &Ui<'_>) {
        if self.next.is_some() || self.decoding.is_pending() {
            return;
        }
        self.deadline = Instant::now();
        let data = self.source.clone();
        self.start(ui, move || {
            decode(
                data,
                Kind::Picture(PictureRequest::Preview),
                PICTURE_TILE_EDGE,
            )
        });
    }

    fn start(&mut self, ui: &Ui<'_>, render: impl FnOnce() -> Option<Frame> + Send + 'static) {
        let deadline = self.deadline;
        self.decoding.start(ui, async move {
            tokio::time::sleep_until(deadline.into()).await;
            let permit = DECODE.acquire().await.ok()?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                render()
            })
            .await
            .ok()?
        });
    }

    pub fn poll(&mut self, now: Instant) -> Option<Frame> {
        let mut frame = self.decoding.poll()??;
        if let Some(next) = frame.next.take() {
            self.deadline = (self.deadline + next.delay).max(now);
            self.next = Some(next);
        }
        Some(frame)
    }
}

type Reader = gif::Decoder<Cursor<Arc<[u8]>>>;

pub(super) struct Decoder {
    data: Arc<[u8]>,
    reader: Reader,
    canvas: Arc<[u8]>,
    clear: Option<Region>,
    repeats: Repeat,
    restart: bool,
    delay: Duration,
    kind: Kind,
    width: u32,
}

struct Region {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

impl Region {
    fn rows<'a>(&self, pixels: &'a mut [u8], stride: usize) -> impl Iterator<Item = &'a mut [u8]> {
        let start = self.left * 4;
        let end = start + self.width * 4;
        pixels
            .chunks_exact_mut(stride)
            .skip(self.top)
            .take(self.height)
            .map(move |row| &mut row[start..end])
    }
}

fn open(data: &Arc<[u8]>) -> Option<Reader> {
    let mut options = DecodeOptions::new();
    options.check_frame_consistency(true);
    let mut reader = options.read_info(Cursor::new(data.clone())).ok()?;
    reader.next_frame_info().ok()??;
    Some(reader)
}

pub(super) fn decode(data: Arc<[u8]>, kind: Kind, width: u32) -> Option<Frame> {
    let reader = open(&data)?;
    let (w, h) = (reader.width(), reader.height());
    if w == 0 || h == 0 {
        return None;
    }
    let count = usize::from(w).checked_mul(usize::from(h))?;
    let len = std::alloc::Layout::array::<[u8; 4]>(count).ok()?.size();
    picture_decode_limits()
        .reserve(len as u64 * 2 + count as u64)
        .ok()?;
    Box::new(Decoder {
        data,
        repeats: reader.repeat(),
        reader,
        canvas: std::iter::repeat_n(0, len).collect(),
        clear: None,
        restart: false,
        delay: Duration::ZERO,
        kind,
        width,
    })
    .advance()
}

impl Decoder {
    fn advance(mut self: Box<Self>) -> Option<Frame> {
        if self.restart {
            self.reader = open(&self.data)?;
            self.clear = None;
            self.canvas = std::iter::repeat_n(0, self.canvas.len()).collect();
            self.restart = false;
        }
        let first = self.delay.is_zero();
        let original = self.composite()?;
        let more = match self.reader.next_frame_info() {
            Ok(Some(_)) => true,
            Ok(None) if !first => self.repeat(),
            _ => false,
        };
        let (w, h) = original.size();
        let (bitmap, full) = match self.kind {
            Kind::Picture(_) if w.max(h) > PICTURE_TILE_EDGE => (
                picture_thumbnail(&original, PICTURE_TILE_EDGE)?,
                Some(Picture::new(original)),
            ),
            Kind::Thumbnail | Kind::Emote => {
                let mut image = if matches!(self.kind, Kind::Thumbnail) {
                    widescreen_bitmap(original)?
                } else {
                    original
                };
                if image.size().0.max(image.size().1) > self.width {
                    image = picture_thumbnail(&image, self.width)?;
                }
                (image, None)
            }
            _ => (original, None),
        };
        Some(Frame {
            bitmap,
            full,
            next: more.then_some(self),
        })
    }

    fn repeat(&mut self) -> bool {
        match &mut self.repeats {
            Repeat::Finite(0) => return false,
            Repeat::Finite(n) => *n -= 1,
            Repeat::Infinite => {}
        }
        self.restart = true;
        true
    }

    fn composite(&mut self) -> Option<Bitmap> {
        let w = self.reader.width();
        let h = self.reader.height();
        let frame = self.reader.current_frame_info()?;
        let region = Region {
            left: frame.left.into(),
            top: frame.top.into(),
            width: frame.width.into(),
            height: frame.height.into(),
        };
        if region.width == 0 || region.height == 0 {
            return None;
        }
        let transparent = frame.transparent;
        let disposal = frame.dispose;
        self.delay = Duration::from_millis(match frame.delay {
            0 | 1 => 100,
            n => u64::from(n) * 10,
        });
        let mut indices = vec![0; region.width * region.height];
        self.reader.read_into_buffer(&mut indices).ok()?;
        let palette = self.reader.palette().ok()?;
        let stride = usize::from(w) * 4;
        if let Some(clear) = self.clear.take() {
            for row in clear.rows(Arc::make_mut(&mut self.canvas), stride) {
                row.fill(0);
            }
        }
        let previous = (disposal == DisposalMethod::Previous).then(|| self.canvas.clone());
        let pixels = Arc::make_mut(&mut self.canvas);
        for (row, src) in region
            .rows(pixels, stride)
            .zip(indices.chunks_exact(region.width))
        {
            for (pixel, &index) in row.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                if Some(index) != transparent {
                    let i = usize::from(index) * 3;
                    pixel[..3].copy_from_slice(palette.get(i..i + 3)?);
                    pixel[3] = 255;
                }
            }
        }
        if disposal == DisposalMethod::Background {
            self.clear = Some(region);
        }
        let output = if let Some(previous) = previous {
            std::mem::replace(&mut self.canvas, previous)
        } else {
            self.canvas.clone()
        };
        Bitmap::from_rgba(w.into(), h.into(), output)
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use anyhow::Context;
    use gif::{Encoder, Frame as GifFrame};

    use super::*;

    const CLEAR: [u8; 4] = [0; 4];
    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    fn row(left: u16, top: u16, pixels: &[u8]) -> GifFrame<'_> {
        GifFrame {
            left,
            top,
            width: pixels.len() as u16,
            height: 1,
            transparent: Some(0),
            buffer: Cow::Borrowed(pixels),
            ..GifFrame::default()
        }
    }

    fn fixture(repeat: Repeat, frames: &[GifFrame<'_>]) -> anyhow::Result<Arc<[u8]>> {
        let palette = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
        let mut encoder = Encoder::new(Vec::new(), 2, 2, &palette)?;
        encoder.set_repeat(repeat)?;
        for frame in frames {
            encoder.write_frame(frame)?;
        }
        Ok(encoder.into_inner()?.into())
    }

    #[test]
    fn transparent_subframes_restore_or_clear_only_their_region() -> anyhow::Result<()> {
        let frames = [
            row(0, 1, &[1, 1]),
            GifFrame {
                dispose: DisposalMethod::Previous,
                ..row(0, 1, &[0, 2])
            },
            GifFrame {
                dispose: DisposalMethod::Background,
                ..row(0, 1, &[3])
            },
            row(1, 0, &[1]),
        ];
        let mut frame = decode(fixture(Repeat::Finite(0), &frames)?, Kind::Emote, 64);
        for expected in [
            [CLEAR, CLEAR, RED, RED],
            [CLEAR, CLEAR, RED, GREEN],
            [CLEAR, CLEAR, BLUE, RED],
            [CLEAR, RED, CLEAR, RED],
        ] {
            let current = frame.context("missing composited frame")?;
            assert_eq!(current.bitmap.rgba(), expected.as_flattened());
            frame = current.next.and_then(Decoder::advance);
        }
        assert!(frame.is_none());
        Ok(())
    }

    #[test]
    fn each_repeat_starts_with_a_clean_canvas() -> anyhow::Result<()> {
        let frames = [row(0, 0, &[1]), row(1, 1, &[2])];
        for (repeat, passes) in [
            (Repeat::Finite(0), 1),
            (Repeat::Finite(2), 3),
            (Repeat::Infinite, 5),
        ] {
            let mut frame = decode(fixture(repeat, &frames)?, Kind::Emote, 64);
            for _ in 0..passes {
                for expected in [[RED, CLEAR, CLEAR, CLEAR], [RED, CLEAR, CLEAR, GREEN]] {
                    let current = frame.context("animation stopped early")?;
                    assert_eq!(current.bitmap.rgba(), expected.as_flattened());
                    frame = current.next.and_then(Decoder::advance);
                }
            }
            assert_eq!(frame.is_some(), repeat == Repeat::Infinite);
        }
        Ok(())
    }

    #[test]
    fn a_single_frame_never_schedules_a_repeat() -> anyhow::Result<()> {
        let data = fixture(Repeat::Infinite, &[row(0, 0, &[1])])?;
        let frame = decode(data, Kind::Emote, 64).context("single frame rejected")?;
        assert!(frame.next.is_none());
        Ok(())
    }

    #[test]
    fn the_display_shares_the_canvas_and_past_frames_are_released() -> anyhow::Result<()> {
        let data = fixture(Repeat::Infinite, &[row(0, 0, &[1]), row(1, 1, &[2])])?;
        let mut frame = decode(
            data.clone(),
            Kind::Picture(PictureRequest::List),
            PICTURE_TILE_EDGE,
        )
        .context("missing animation")?;
        for _ in 0..24 {
            let decoder = frame.next.context("animation stopped")?;
            assert!(Arc::ptr_eq(&data, &decoder.data));
            assert_eq!(frame.bitmap.rgba().as_ptr(), decoder.canvas.as_ptr());
            let old = Arc::downgrade(&decoder.canvas);
            frame = decoder.advance().context("missing frame")?;
            assert!(old.upgrade().is_none());
        }
        Ok(())
    }

    #[test]
    fn frame_delays_use_centiseconds_with_a_short_delay_fallback() -> anyhow::Result<()> {
        let frames = [0, 1, 2, 17].map(|delay| GifFrame {
            delay,
            ..row(0, 0, &[1])
        });
        let mut frame = decode(fixture(Repeat::Infinite, &frames)?, Kind::Emote, 64);
        for millis in [100, 100, 20, 170] {
            let next = frame.and_then(|f| f.next).context("missing frame delay")?;
            assert_eq!(next.delay, Duration::from_millis(millis));
            frame = next.advance();
        }
        Ok(())
    }

    #[test]
    fn invalid_regions_are_rejected_before_compositing() -> anyhow::Result<()> {
        for invalid in [row(1, 0, &[1, 2]), row(0, 2, &[1]), row(u16::MAX, 0, &[1])] {
            let data = fixture(Repeat::Infinite, &[invalid])?;
            assert!(decode(data, Kind::Emote, 64).is_none());
        }
        Ok(())
    }
}
