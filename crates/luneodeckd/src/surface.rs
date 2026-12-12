//! Output side of the deck: the real device or a fake that writes one PNG of
//! the whole deck to `$XDG_RUNTIME_DIR/luneodeck/fake/deck.png`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use elgato_streamdeck::StreamDeck;
use elgato_streamdeck::images::ImageRect;
use elgato_streamdeck::info::ImageRotation;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImage, Rgb, RgbImage, imageops};
use luneodeck_core::model::{Model, SEGMENT_W};

pub const KEY_SIZE: u32 = 120;
pub const STRIP_H: u32 = 100;

pub trait Surface: Send {
    fn set_brightness(&mut self, percent: u8) -> Result<()>;
    /// Queues a 120x120 key image; visible after [`Surface::flush`].
    fn set_key(&mut self, key: u8, img: &RgbImage) -> Result<()>;
    /// Writes part of the strip at `x` (shown immediately on the device).
    fn set_strip(&mut self, x: u16, img: &RgbImage) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}

/// The real device. Keys are rendered at 120 px and scaled here to the
/// device's size (the library would use nearest neighbour). Rotated strips
/// (Stream Deck + XL: a portrait 100×1200 panel) only show full writes, so
/// their segments go through a landscape buffer that is rotated and written
/// whole.
pub struct DeckSurface {
    deck: StreamDeck,
    /// Native key size; `None` for a deck without a display (pedal).
    key_size: Option<(u32, u32)>,
    rotated: Option<(ImageRotation, RgbImage)>,
}

impl DeckSurface {
    pub fn new(deck: StreamDeck) -> Self {
        let rotated = deck.kind().lcd_image_format().and_then(|f| {
            let (w, h) = deck.kind().lcd_strip_size()?;
            let (w, h) = (u32::try_from(w.max(h)).ok()?, u32::try_from(w.min(h)).ok()?);
            matches!(f.rotation, ImageRotation::Rot90 | ImageRotation::Rot270)
                .then(|| (f.rotation, RgbImage::new(w, h)))
        });
        let kind = deck.kind();
        let key_size = kind.is_visual().then(|| {
            let (w, h) = kind.key_image_format().size;
            (w as u32, h as u32)
        });
        Self {
            deck,
            key_size,
            rotated,
        }
    }
}

impl Surface for DeckSurface {
    fn set_brightness(&mut self, percent: u8) -> Result<()> {
        Ok(self.deck.set_brightness(percent)?)
    }

    fn set_key(&mut self, key: u8, img: &RgbImage) -> Result<()> {
        let Some((w, h)) = self.key_size else {
            return Ok(());
        };
        let img = if img.dimensions() == (w, h) {
            img.clone()
        } else {
            imageops::resize(img, w, h, FilterType::Triangle)
        };
        Ok(self
            .deck
            .set_button_image(key, DynamicImage::ImageRgb8(img))?)
    }

    fn set_strip(&mut self, x: u16, img: &RgbImage) -> Result<()> {
        let Some((rotation, buf)) = &mut self.rotated else {
            let rect = ImageRect::from_image(DynamicImage::ImageRgb8(img.clone()))?;
            return Ok(self.deck.write_lcd(x, 0, &rect)?);
        };
        imageops::replace(buf, img, i64::from(x), 0);
        let native = match rotation {
            ImageRotation::Rot90 => imageops::rotate90(buf),
            _ => imageops::rotate270(buf),
        };
        let rect = ImageRect::from_image(DynamicImage::ImageRgb8(native))?;
        Ok(self.deck.write_lcd(0, 0, &rect)?)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(self.deck.flush()?)
    }
}

// Composite layout: keys are spread over the strip width like on the
// device; encoders are drawn as placeholders below the strip.
const MARGIN: u32 = 20;
const ROW_GAP: u32 = 20;
const KNOB: u32 = 60;
const BODY: Rgb<u8> = Rgb([18, 18, 18]);

/// Horizontal distance between key origins: spread over the strip like on
/// the device, else packed.
fn pitch(model: Model) -> u32 {
    let cols = model.columns() as u32;
    if model.has_strip() {
        model.strip_width() / cols
    } else {
        KEY_SIZE + ROW_GAP
    }
}

/// Width of the deck face (keys and strip) without margins.
fn face_width(model: Model) -> u32 {
    model
        .strip_width()
        .max(model.columns() as u32 * pitch(model) - ROW_GAP)
}

/// Where a key sits in the composite image.
pub fn key_origin(model: Model, key: u8) -> (u32, u32) {
    let cols = model.columns() as u32;
    let (col, row) = (u32::from(key) % cols, u32::from(key) / cols);
    let pitch = pitch(model);
    // The key block is centred on the face.
    let left = (face_width(model) - (cols - 1) * pitch - KEY_SIZE) / 2;
    (
        MARGIN + left + col * pitch,
        MARGIN + row * (KEY_SIZE + ROW_GAP),
    )
}

/// Bottom of the key rows.
fn keys_bottom(model: Model) -> u32 {
    let rows = model.rows() as u32;
    MARGIN + rows * KEY_SIZE + (rows - 1) * ROW_GAP
}

fn strip_y(model: Model) -> u32 {
    keys_bottom(model) + 20
}

pub struct FakeSurface {
    model: Model,
    canvas: RgbImage,
    path: PathBuf,
}

impl FakeSurface {
    pub fn new(model: Model) -> Result<Self> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .context("XDG_RUNTIME_DIR not set")?
            .join("luneodeck/fake");
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        Ok(Self::at(model, dir.join("deck.png")))
    }

    fn at(model: Model, path: PathBuf) -> Self {
        let knob_y = strip_y(model) + STRIP_H + 20;
        let width = face_width(model) + 2 * MARGIN;
        let height = if model.has_strip() {
            knob_y + KNOB + MARGIN
        } else {
            keys_bottom(model) + MARGIN
        };
        let mut canvas = RgbImage::from_pixel(width, height, BODY);
        let knob = RgbImage::from_pixel(KNOB, KNOB, Rgb([60, 60, 60]));
        for i in 0..model.dials() as u32 {
            // Fits by construction of the canvas size.
            let _ = canvas.copy_from(
                &knob,
                MARGIN + i * SEGMENT_W + (SEGMENT_W - KNOB) / 2,
                knob_y,
            );
        }
        Self {
            model,
            canvas,
            path,
        }
    }

    fn blit(&mut self, x: u32, y: u32, img: &RgbImage) -> Result<()> {
        self.canvas
            .copy_from(img, x, y)
            .context("image outside the deck")
    }
}

impl Surface for FakeSurface {
    fn set_brightness(&mut self, _percent: u8) -> Result<()> {
        Ok(())
    }

    fn set_key(&mut self, key: u8, img: &RgbImage) -> Result<()> {
        anyhow::ensure!(
            usize::from(key) < self.model.keys(),
            "key {key} out of range"
        );
        if !self.model.has_display() {
            return Ok(());
        }
        let (x, y) = key_origin(self.model, key);
        self.blit(x, y, img)
    }

    fn set_strip(&mut self, x: u16, img: &RgbImage) -> Result<()> {
        anyhow::ensure!(self.model.has_strip(), "this deck has no strip");
        self.blit(MARGIN + u32::from(x), strip_y(self.model), img)?;
        // The device shows strip writes immediately.
        self.flush()
    }

    fn flush(&mut self) -> Result<()> {
        // Write + rename so viewers never see a half-written file.
        let tmp = self.path.with_extension("png.tmp");
        self.canvas
            .save_with_format(&tmp, image::ImageFormat::Png)
            .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).context("rename deck.png")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_places_keys_and_strip() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("luneodeck-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("deck.png");
        let mut f = FakeSurface::at(Model::Plus, path.clone());
        let red = Rgb([255, 0, 0]);
        let blue = Rgb([0, 0, 255]);
        f.set_key(5, &RgbImage::from_pixel(KEY_SIZE, KEY_SIZE, red))?;
        f.set_strip(600, &RgbImage::from_pixel(200, STRIP_H, blue))?;
        assert!(f.set_key(8, &RgbImage::new(KEY_SIZE, KEY_SIZE)).is_err());

        let png = image::open(&path)?.to_rgb8();
        let (kx, ky) = key_origin(Model::Plus, 5);
        let strip = strip_y(Model::Plus);
        assert_eq!(*png.get_pixel(kx + 60, ky + 60), red);
        assert_eq!(*png.get_pixel(kx - 1, ky), BODY);
        assert_eq!(*png.get_pixel(MARGIN + 700, strip + 50), blue);
        assert_eq!(*png.get_pixel(MARGIN + 100, strip + 50), BODY);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn decks_without_strip_pack_their_keys() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("luneodeck-fake-mk2-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("deck.png");
        let mut f = FakeSurface::at(Model::Mk2, path.clone());
        let red = Rgb([255, 0, 0]);
        f.set_key(14, &RgbImage::from_pixel(KEY_SIZE, KEY_SIZE, red))?;
        assert!(f.set_strip(0, &RgbImage::new(200, STRIP_H)).is_err());
        f.flush()?;
        let png = image::open(&path)?.to_rgb8();
        assert_eq!(png.width(), 5 * KEY_SIZE + 4 * ROW_GAP + 2 * MARGIN);
        assert_eq!(png.height(), 3 * KEY_SIZE + 2 * ROW_GAP + 2 * MARGIN);
        assert_eq!(key_origin(Model::Mk2, 0), (MARGIN, MARGIN));
        let (kx, ky) = key_origin(Model::Mk2, 14);
        assert_eq!(*png.get_pixel(kx + 60, ky + 60), red);
        // The pedal shows nothing but accepts its three keys.
        let mut p = FakeSurface::at(Model::Pedal, dir.join("pedal.png"));
        assert!(p.set_key(2, &RgbImage::new(KEY_SIZE, KEY_SIZE)).is_ok());
        assert!(p.set_key(3, &RgbImage::new(KEY_SIZE, KEY_SIZE)).is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn xl_composite_has_four_rows_of_nine() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("luneodeck-fake-xl-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("deck.png");
        let mut f = FakeSurface::at(Model::PlusXl, path.clone());
        let red = Rgb([255, 0, 0]);
        f.set_key(35, &RgbImage::from_pixel(KEY_SIZE, KEY_SIZE, red))?;
        f.set_strip(1000, &RgbImage::from_pixel(200, STRIP_H, red))?;
        assert!(f.set_key(36, &RgbImage::new(KEY_SIZE, KEY_SIZE)).is_err());
        let png = image::open(&path)?.to_rgb8();
        assert_eq!(png.width(), 1200 + 2 * MARGIN);
        let (kx, ky) = key_origin(Model::PlusXl, 35);
        assert_eq!(ky, MARGIN + 3 * (KEY_SIZE + ROW_GAP));
        assert_eq!(*png.get_pixel(kx + 60, ky + 60), red);
        assert_eq!(
            *png.get_pixel(MARGIN + 1100, strip_y(Model::PlusXl) + 50),
            red
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
