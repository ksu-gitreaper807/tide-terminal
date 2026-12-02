//! Inline image previews built from the terminal's existing color cells.
use anyhow::{Context, Result, ensure};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, Rgba, RgbaImage, imageops};
use std::{
    fs::OpenOptions,
    io::{self, BufReader, BufWriter, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 128 * 1024 * 1024;

pub fn run(path: &Path, width: Option<u16>, height: Option<u16>) -> Result<()> {
    let image = decode(path)?;
    let size = tide_terminal::platform::terminal_winsize(libc::STDOUT_FILENO);
    let (cols, rows, pixel_aspect) = match size {
        Some(size) => {
            let aspect = if size.ws_xpixel > 0 && size.ws_ypixel > 0 {
                (2. * f64::from(size.ws_xpixel) * f64::from(size.ws_row)
                    / (f64::from(size.ws_ypixel) * f64::from(size.ws_col)))
                .clamp(0.25, 4.)
            } else {
                1.
            };
            (
                size.ws_col.saturating_sub(1).max(1),
                size.ws_row.saturating_sub(2).max(1),
                aspect,
            )
        }
        None => (width.unwrap_or(79), height.unwrap_or(24), 1.),
    };
    let (w, h) = fit(
        image.width(),
        image.height(),
        u32::from(width.unwrap_or(240).min(cols)),
        2 * u32::from(height.unwrap_or(120).min(rows)),
        pixel_aspect,
    );

    let grid = image
        .resize_exact(w, h, imageops::FilterType::Triangle)
        .into_rgba8();
    let mut out = BufWriter::new(io::stdout().lock());
    let result = render(&grid, &mut out).and_then(|()| out.flush());
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other.context("Could not write image preview"),
    }
}

fn decode(path: &Path) -> Result<DynamicImage> {
    // A file replaced by a FIFO between lookup and open must not block.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Could not open image {}", path.display()))?;
    let metadata = file.metadata().context("Could not inspect image file")?;
    ensure!(metadata.is_file(), "Image preview requires a regular file");
    ensure!(
        metadata.len() <= MAX_FILE_BYTES,
        "Image file exceeds 64 MiB"
    );

    let mut reader = ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits.clone());
    let mut decoder = reader
        .into_decoder()
        .context("Could not read image (expected PNG, JPEG, GIF, or WebP)")?;
    let (width, height) = decoder.dimensions();
    ensure!(
        width != 0 && height != 0,
        "Image dimensions must be positive"
    );
    ensure!(
        u64::from(width) * u64::from(height) <= 24_000_000,
        "Image exceeds 24 megapixels"
    );
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = decoder
        .orientation()
        .context("Could not read image orientation")?;
    let mut image = DynamicImage::from_decoder(decoder).context("Could not decode image")?;
    image.apply_orientation(orientation);
    Ok(image)
}

// Each output sample spans one column and half of a text row.
fn fit(width: u32, height: u32, cols: u32, half_rows: u32, pixel_aspect: f64) -> (u32, u32) {
    let width = f64::from(width) / pixel_aspect;
    let height = f64::from(height);
    let scale = (f64::from(cols) / width)
        .min(f64::from(half_rows) / height)
        .min(1.);
    (
        ((width * scale).round() as u32).clamp(1, cols),
        ((height * scale).round() as u32).clamp(1, half_rows),
    )
}

fn composite(pixel: Rgba<u8>, x: u32, y: u32) -> [u8; 3] {
    let Rgba([r, g, b, alpha]) = pixel;
    let backing = if (x / 4 + y / 4).is_multiple_of(2) {
        46
    } else {
        78
    };
    let alpha = u16::from(alpha);
    [r, g, b].map(|color| ((u16::from(color) * alpha + backing * (255 - alpha) + 127) / 255) as u8)
}

fn render(grid: &RgbaImage, out: &mut impl Write) -> io::Result<()> {
    out.write_all(b"\x1b[0m")?;
    for y in (0..grid.height()).step_by(2) {
        let mut foreground = None;
        let mut background = None;
        for x in 0..grid.width() {
            let top = composite(*grid.get_pixel(x, y), x, y);
            let bottom = grid
                .get_pixel_checked(x, y + 1)
                .map(|p| composite(*p, x, y + 1));
            if background != bottom {
                if let Some([r, g, b]) = bottom {
                    write!(out, "\x1b[48;2;{r};{g};{b}m")?;
                } else {
                    out.write_all(b"\x1b[49m")?;
                }
                background = bottom;
            }
            if bottom == Some(top) {
                out.write_all(b" ")?;
            } else {
                if foreground != Some(top) {
                    let [r, g, b] = top;
                    write!(out, "\x1b[38;2;{r};{g};{b}m")?;
                    foreground = Some(top);
                }
                out.write_all("▀".as_bytes())?;
            }
        }
        out.write_all(b"\x1b[0m\r\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_respects_both_bounds_and_non_square_terminal_samples() {
        assert_eq!(fit(400, 200, 80, 20, 1.), (40, 20));
        assert_eq!(fit(400, 200, 80, 20, 0.8), (50, 20));
        assert_eq!(fit(40, 1000, 80, 30, 1.), (1, 30));
        assert_eq!(fit(600, 1, 80, 30, 1.), (80, 1));
        assert_eq!(fit(8, 6, 80, 30, 1.), (8, 6));
    }

    #[test]
    fn odd_last_row_and_transparency_render_without_leaking_colors() {
        let grid = RgbaImage::from_fn(1, 3, |_, y| {
            [
                Rgba([10, 20, 30, 255]),
                Rgba([40, 50, 60, 255]),
                Rgba([255, 0, 0, 0]),
            ][y as usize]
        });
        let mut bytes = Vec::new();
        render(&grid, &mut bytes).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "\x1b[0m\x1b[48;2;40;50;60m\x1b[38;2;10;20;30m▀\x1b[0m\r\n\x1b[38;2;46;46;46m▀\x1b[0m\r\n"
        );
    }
}
