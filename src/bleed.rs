use anyhow::{Context, Result};
use image::{imageops::blur, DynamicImage, ImageBuffer, Rgba};
use std::path::Path;

/// Depth of edge strip to extract and blur (in pixels)
/// Larger values create smoother transitions but cost more performance
const EDGE_STRIP_DEPTH: u32 = 3;

/// Gaussian blur sigma for edge smoothing
/// Larger values create more blur, smaller values preserve more detail
const BLUR_SIGMA: f32 = 1.5;

/// Largest corner radius, as a fraction of the shorter image side, that is
/// still plausible as a card's rounded corner. Anything wider is treated as a
/// uniform border rather than a corner arc, and left alone.
const MAX_CORNER_RADIUS_FRACTION: f32 = 0.15;

/// Per-channel tolerance when matching an opaque corner background colour
const CORNER_COLOR_TOLERANCE: i32 = 12;

/// Alpha at or below this counts as transparent
const CORNER_ALPHA_THRESHOLD: u8 = 128;

/// How far inside the detected arc replacement colour is sampled, in pixels.
/// The arc is anti-aliased against the background, so sampling right at the
/// edge would drag that pale fringe back into the fill.
const CORNER_SAMPLE_INSET: f32 = 4.0;

/// How far the fill area reaches inside the arc, in pixels, to swallow the
/// band where the arc is anti-aliased against the background. Pixels there
/// are part background, so leaving them prints as a pale fringe.
const CORNER_FRINGE_DEPTH: f32 = 2.0;

/// What sits outside a card image's rounded corners: either nothing
/// (transparent) or a flat colour, typically the white a transparent PNG
/// picked up on its way through a JPEG.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CornerBackground {
    Transparent,
    Color([u8; 3]),
}

impl CornerBackground {
    fn matches(&self, pixel: &Rgba<u8>) -> bool {
        match self {
            CornerBackground::Transparent => pixel[3] <= CORNER_ALPHA_THRESHOLD,
            CornerBackground::Color(color) => {
                pixel[3] > CORNER_ALPHA_THRESHOLD
                    && (0..3).all(|c| {
                        (pixel[c] as i32 - color[c] as i32).abs() <= CORNER_COLOR_TOLERANCE
                    })
            }
        }
    }
}

/// Decide what, if anything, fills the area outside a rounded corner.
/// All four corners have to agree, and the flat-colour case additionally
/// requires that the colour is *not* present halfway along any edge - that
/// would make it a border, and filling a border would eat into the card.
fn detect_corner_background(img: &ImageBuffer<Rgba<u8>, Vec<u8>>) -> Option<CornerBackground> {
    let (width, height) = img.dimensions();
    if width < 8 || height < 8 {
        return None;
    }

    let corners = [
        (0, 0),
        (width - 1, 0),
        (0, height - 1),
        (width - 1, height - 1),
    ];
    let corner_pixels: Vec<Rgba<u8>> = corners.iter().map(|&(x, y)| *img.get_pixel(x, y)).collect();

    if corner_pixels.iter().all(|p| p[3] <= CORNER_ALPHA_THRESHOLD) {
        return Some(CornerBackground::Transparent);
    }

    let first = corner_pixels[0];
    let candidate = CornerBackground::Color([first[0], first[1], first[2]]);
    if corner_pixels.iter().any(|p| !candidate.matches(p)) {
        return None;
    }

    let edge_midpoints = [
        (width / 2, 0),
        (width / 2, height - 1),
        (0, height / 2),
        (width - 1, height / 2),
    ];
    if edge_midpoints
        .iter()
        .any(|&(x, y)| candidate.matches(img.get_pixel(x, y)))
    {
        return None;
    }

    Some(candidate)
}

/// Estimate the corner radius in pixels by walking inward from each corner
/// along both of its edges. For a rounded rectangle those two runs measure the
/// same arc, so they have to agree with each other and across all four
/// corners; when they don't, the image isn't a rounded card and `None` is
/// returned.
///
/// A run is shorter than the radius it comes from: the arc's centre sits at
/// `(r, r)`, so the background along the top row ends where
/// `(r - run - 0.5)^2 + (r - 0.5)^2 = r^2`, which solves to
/// `r = run + 0.5 + sqrt(run + 0.5) + 0.5`.
fn detect_corner_radius(
    img: &ImageBuffer<Rgba<u8>, Vec<u8>>,
    background: CornerBackground,
) -> Option<f32> {
    let (width, height) = img.dimensions();
    let max_run = (width.min(height) as f32 * MAX_CORNER_RADIUS_FRACTION) as u32;
    if max_run < 2 {
        return None;
    }

    let mut shortest = u32::MAX;
    let mut longest = 0;

    for &(corner_x, corner_y, step_x, step_y) in &[
        (0i64, 0i64, 1i64, 1i64),
        (width as i64 - 1, 0, -1, 1),
        (0, height as i64 - 1, 1, -1),
        (width as i64 - 1, height as i64 - 1, -1, -1),
    ] {
        let mut horizontal = 0;
        while horizontal <= max_run
            && background.matches(img.get_pixel(
                (corner_x + step_x * horizontal as i64) as u32,
                corner_y as u32,
            ))
        {
            horizontal += 1;
        }

        let mut vertical = 0;
        while vertical <= max_run
            && background.matches(img.get_pixel(
                corner_x as u32,
                (corner_y + step_y * vertical as i64) as u32,
            ))
        {
            vertical += 1;
        }

        if horizontal == 0 || vertical == 0 || horizontal > max_run || vertical > max_run {
            return None;
        }
        if horizontal.abs_diff(vertical) > 2 + horizontal.max(vertical) / 4 {
            return None;
        }

        shortest = shortest.min(horizontal.min(vertical));
        longest = longest.max(horizontal.max(vertical));
    }

    if longest.abs_diff(shortest) > 2 + longest / 4 {
        return None;
    }

    let run = longest as f32 + 0.5;
    Some(run + run.sqrt() + 0.5)
}

/// Sample the image at continuous coordinates, where pixel `(i, j)`'s centre
/// sits at `(i + 0.5, j + 0.5)`. Coordinates outside the image are clamped.
fn sample_bilinear(img: &ImageBuffer<Rgba<u8>, Vec<u8>>, x: f32, y: f32) -> Rgba<u8> {
    let (width, height) = img.dimensions();
    let fx = (x - 0.5).clamp(0.0, (width - 1) as f32);
    let fy = (y - 0.5).clamp(0.0, (height - 1) as f32);

    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let p00 = img.get_pixel(x0, y0);
    let p10 = img.get_pixel(x1, y0);
    let p01 = img.get_pixel(x0, y1);
    let p11 = img.get_pixel(x1, y1);

    let mut out = Rgba([0u8; 4]);
    for c in 0..4 {
        let top = p00[c] as f32 * (1.0 - tx) + p10[c] as f32 * tx;
        let bottom = p01[c] as f32 * (1.0 - tx) + p11[c] as f32 * tx;
        out[c] = (top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Square off a card image whose rounded corners are already baked in.
///
/// Card scans normally carry the card's rounded corners, with transparent or
/// white pixels outside the arc. Extending those pixels outward - which is all
/// edge replication can do - paints a pale wedge into the bleed at exactly the
/// corner that gets cut, which is where a misaligned cut shows up most.
///
/// Every pixel outside the arc is instead replaced by the artwork it points
/// at: the colour found by walking from the arc's centre through that pixel
/// and stopping just inside the arc. That extends the border radially into the
/// corner, so the squared image bleeds like a full-bleed card.
///
/// Returns `None` when the image has no detectable rounded corners, in which
/// case it should be used unchanged.
pub fn square_rounded_corners(
    img: &ImageBuffer<Rgba<u8>, Vec<u8>>,
) -> Option<ImageBuffer<Rgba<u8>, Vec<u8>>> {
    let background = detect_corner_background(img)?;
    let radius = detect_corner_radius(img, background)?;

    let (width, height) = img.dimensions();
    let box_size = (radius.ceil() as u32 + 1).min(width / 2).min(height / 2);
    if box_size == 0 {
        return None;
    }
    // Everything this far out from the arc's centre is background or the
    // fringe blending into it
    let fill_beyond = (radius - CORNER_FRINGE_DEPTH).max(0.5);
    let sample_radius = (radius - CORNER_SAMPLE_INSET).max(0.5);

    let mut out = img.clone();

    // (arc centre, top-left pixel of the corner box) for each corner
    let corners = [
        (radius, radius, 0, 0),
        (width as f32 - radius, radius, width - box_size, 0),
        (radius, height as f32 - radius, 0, height - box_size),
        (
            width as f32 - radius,
            height as f32 - radius,
            width - box_size,
            height - box_size,
        ),
    ];

    for (center_x, center_y, box_x, box_y) in corners {
        for y in box_y..box_y + box_size {
            for x in box_x..box_x + box_size {
                let dx = x as f32 + 0.5 - center_x;
                let dy = y as f32 + 0.5 - center_y;
                let distance = (dx * dx + dy * dy).sqrt();

                // Outside the arc by geometry, or background the measured
                // radius did not quite reach - the estimate is off by a pixel
                // or so on corners that aren't perfectly circular
                if distance <= fill_beyond && !background.matches(img.get_pixel(x, y)) {
                    continue;
                }
                if distance <= f32::EPSILON {
                    continue;
                }

                let scale = sample_radius / distance;
                let mut sampled =
                    sample_bilinear(img, center_x + dx * scale, center_y + dy * scale);
                sampled[3] = 255;
                out.put_pixel(x, y, sampled);
            }
        }
    }

    Some(out)
}

/// Calculate bleed pixels based on actual image dimensions and card size
/// This is the correct way to calculate bleed - as a proportion of the actual image
/// rather than relying on DPI metadata which may be incorrect or missing.
///
/// # Arguments
/// * `bleed_mm` - The bleed distance in millimeters
/// * `card_size_mm` - The card dimensions in millimeters (width, height)
/// * `image_dimensions` - The actual image dimensions in pixels (width, height)
///
/// # Returns
/// A tuple of (bleed_pixels_x, bleed_pixels_y) representing the bleed in pixels
pub fn calculate_bleed_pixels_from_dimensions(
    bleed_mm: f32,
    card_size_mm: (f32, f32),
    image_dimensions: (u32, u32),
) -> (u32, u32) {
    // Calculate bleed as a fraction of card size
    let bleed_fraction_x = bleed_mm / card_size_mm.0;
    let bleed_fraction_y = bleed_mm / card_size_mm.1;

    // Apply same fraction to image dimensions
    let bleed_pixels_x = (bleed_fraction_x * image_dimensions.0 as f32).round() as u32;
    let bleed_pixels_y = (bleed_fraction_y * image_dimensions.1 as f32).round() as u32;

    (bleed_pixels_x, bleed_pixels_y)
}

/// Apply bleed to an image loaded from a file path
/// Returns a new DynamicImage with bleed applied
pub fn apply_bleed(image_path: &Path, bleed_pixels: u32) -> Result<DynamicImage> {
    let img = image::open(image_path)
        .with_context(|| format!("Failed to open image: {}", image_path.display()))?;

    let bleed_img = apply_bleed_to_image(&img, bleed_pixels);
    Ok(DynamicImage::ImageRgba8(bleed_img))
}

/// Apply bleed to an ImageBuffer (for thumbnail processing)
/// Uses Gaussian blur on edge strips to create smooth, artifact-free bleed regions.
/// Rounded corners baked into the source image are squared off first, so the
/// bleed extends artwork rather than the pale area outside the corner arc.
pub fn apply_bleed_to_thumbnail(
    img: &ImageBuffer<Rgba<u8>, Vec<u8>>,
    bleed_pixels: u32,
) -> ImageBuffer<Rgba<u8>, Vec<u8>> {
    if bleed_pixels == 0 {
        return img.clone();
    }

    let squared = square_rounded_corners(img);
    let img = squared.as_ref().unwrap_or(img);

    let (width, height) = img.dimensions();
    let new_width = width + 2 * bleed_pixels;
    let new_height = height + 2 * bleed_pixels;

    let mut canvas = ImageBuffer::new(new_width, new_height);

    // Copy original image to center
    for y in 0..height {
        for x in 0..width {
            let pixel = img.get_pixel(x, y);
            canvas.put_pixel(x + bleed_pixels, y + bleed_pixels, *pixel);
        }
    }

    // Extract and blur edge strips, then sample from them
    let strip_depth = EDGE_STRIP_DEPTH.min(width).min(height);

    // Top edge: extract strip, blur, and extend
    if strip_depth > 0 {
        let mut top_strip = ImageBuffer::new(width, strip_depth);
        for y in 0..strip_depth {
            for x in 0..width {
                top_strip.put_pixel(x, y, *img.get_pixel(x, y));
            }
        }
        let blurred_top = blur(&top_strip, BLUR_SIGMA);
        let sample_y = strip_depth - 1;
        for y in 0..bleed_pixels {
            for x in 0..width {
                let pixel = blurred_top.get_pixel(x, sample_y);
                canvas.put_pixel(x + bleed_pixels, y, *pixel);
            }
        }
    }

    // Bottom edge: extract strip, blur, and extend
    if strip_depth > 0 {
        let mut bottom_strip = ImageBuffer::new(width, strip_depth);
        let start_y = height - strip_depth;
        for y in 0..strip_depth {
            for x in 0..width {
                bottom_strip.put_pixel(x, y, *img.get_pixel(x, start_y + y));
            }
        }
        let blurred_bottom = blur(&bottom_strip, BLUR_SIGMA);
        for y in 0..bleed_pixels {
            for x in 0..width {
                let pixel = blurred_bottom.get_pixel(x, 0);
                canvas.put_pixel(x + bleed_pixels, height + bleed_pixels + y, *pixel);
            }
        }
    }

    // Left edge: extract strip, blur, and extend
    if strip_depth > 0 {
        let mut left_strip = ImageBuffer::new(strip_depth, height);
        for y in 0..height {
            for x in 0..strip_depth {
                left_strip.put_pixel(x, y, *img.get_pixel(x, y));
            }
        }
        let blurred_left = blur(&left_strip, BLUR_SIGMA);
        let sample_x = strip_depth - 1;
        for y in 0..height {
            for x in 0..bleed_pixels {
                let pixel = blurred_left.get_pixel(sample_x, y);
                canvas.put_pixel(x, y + bleed_pixels, *pixel);
            }
        }
    }

    // Right edge: extract strip, blur, and extend
    if strip_depth > 0 {
        let mut right_strip = ImageBuffer::new(strip_depth, height);
        let start_x = width - strip_depth;
        for y in 0..height {
            for x in 0..strip_depth {
                right_strip.put_pixel(x, y, *img.get_pixel(start_x + x, y));
            }
        }
        let blurred_right = blur(&right_strip, BLUR_SIGMA);
        for y in 0..height {
            for x in 0..bleed_pixels {
                let pixel = blurred_right.get_pixel(0, y);
                canvas.put_pixel(width + bleed_pixels + x, y + bleed_pixels, *pixel);
            }
        }
    }

    // Corner handling: extract corner regions, blur, and sample from center
    if strip_depth > 0 {
        // Top-left corner
        let mut top_left_corner = ImageBuffer::new(strip_depth, strip_depth);
        for y in 0..strip_depth {
            for x in 0..strip_depth {
                top_left_corner.put_pixel(x, y, *img.get_pixel(x, y));
            }
        }
        let blurred_tl = blur(&top_left_corner, BLUR_SIGMA);
        let corner_center = strip_depth / 2;
        let tl_pixel = blurred_tl.get_pixel(corner_center, corner_center);
        for y in 0..bleed_pixels {
            for x in 0..bleed_pixels {
                canvas.put_pixel(x, y, *tl_pixel);
            }
        }

        // Top-right corner
        let mut top_right_corner = ImageBuffer::new(strip_depth, strip_depth);
        let start_x = width - strip_depth;
        for y in 0..strip_depth {
            for x in 0..strip_depth {
                top_right_corner.put_pixel(x, y, *img.get_pixel(start_x + x, y));
            }
        }
        let blurred_tr = blur(&top_right_corner, BLUR_SIGMA);
        let tr_pixel = blurred_tr.get_pixel(corner_center, corner_center);
        for y in 0..bleed_pixels {
            for x in 0..bleed_pixels {
                canvas.put_pixel(width + bleed_pixels + x, y, *tr_pixel);
            }
        }

        // Bottom-left corner
        let mut bottom_left_corner = ImageBuffer::new(strip_depth, strip_depth);
        let start_y = height - strip_depth;
        for y in 0..strip_depth {
            for x in 0..strip_depth {
                bottom_left_corner.put_pixel(x, y, *img.get_pixel(x, start_y + y));
            }
        }
        let blurred_bl = blur(&bottom_left_corner, BLUR_SIGMA);
        let bl_pixel = blurred_bl.get_pixel(corner_center, corner_center);
        for y in 0..bleed_pixels {
            for x in 0..bleed_pixels {
                canvas.put_pixel(x, height + bleed_pixels + y, *bl_pixel);
            }
        }

        // Bottom-right corner
        let mut bottom_right_corner = ImageBuffer::new(strip_depth, strip_depth);
        for y in 0..strip_depth {
            for x in 0..strip_depth {
                bottom_right_corner.put_pixel(x, y, *img.get_pixel(start_x + x, start_y + y));
            }
        }
        let blurred_br = blur(&bottom_right_corner, BLUR_SIGMA);
        let br_pixel = blurred_br.get_pixel(corner_center, corner_center);
        for y in 0..bleed_pixels {
            for x in 0..bleed_pixels {
                canvas.put_pixel(
                    width + bleed_pixels + x,
                    height + bleed_pixels + y,
                    *br_pixel,
                );
            }
        }
    }

    canvas
}

/// Apply bleed to an already-loaded DynamicImage
/// Useful when the image has been pre-processed (e.g. sharpened) in memory
pub fn apply_bleed_to_image(
    img: &DynamicImage,
    bleed_pixels: u32,
) -> ImageBuffer<Rgba<u8>, Vec<u8>> {
    let rgba_img = img.to_rgba8();
    apply_bleed_to_thumbnail(&rgba_img, bleed_pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn test_apply_bleed_to_thumbnail_dimensions() {
        // Create a 100x100 test image
        let img = ImageBuffer::from_fn(100, 100, |x, y| {
            if x < 50 && y < 50 {
                Rgba([255, 0, 0, 255]) // Red
            } else if x >= 50 && y < 50 {
                Rgba([0, 255, 0, 255]) // Green
            } else if x < 50 && y >= 50 {
                Rgba([0, 0, 255, 255]) // Blue
            } else {
                Rgba([255, 255, 0, 255]) // Yellow
            }
        });

        // Apply 10 pixels of bleed
        let bleed_img = apply_bleed_to_thumbnail(&img, 10);

        // Check dimensions: 100x100 + 2*10 = 120x120
        assert_eq!(bleed_img.dimensions(), (120, 120));
    }

    #[test]
    fn test_apply_bleed_to_thumbnail_zero_bleed() {
        // Create a 50x50 test image
        let img = ImageBuffer::from_fn(50, 50, |_, _| Rgba([128, 128, 128, 255]));

        // Apply 0 pixels of bleed (should return identical image)
        let bleed_img = apply_bleed_to_thumbnail(&img, 0);

        assert_eq!(img.dimensions(), bleed_img.dimensions());
        assert_eq!(img, bleed_img);
    }

    #[test]
    fn test_edge_extension() {
        // Create a simple 2x2 test image with distinct colors
        let mut img = ImageBuffer::new(2, 2);
        img.put_pixel(0, 0, Rgba([255, 0, 0, 255])); // Top-left: Red
        img.put_pixel(1, 0, Rgba([0, 255, 0, 255])); // Top-right: Green
        img.put_pixel(0, 1, Rgba([0, 0, 255, 255])); // Bottom-left: Blue
        img.put_pixel(1, 1, Rgba([255, 255, 0, 255])); // Bottom-right: Yellow

        // Apply 1 pixel of bleed
        let bleed_img = apply_bleed_to_thumbnail(&img, 1);

        // Check dimensions: 2x2 + 2*1 = 4x4
        assert_eq!(bleed_img.dimensions(), (4, 4));

        // With blur, corners will be blended versions of nearby pixels
        // For very small images (2x2), the corner extraction captures the entire image,
        // so after blur all corners will be mixed. We verify corners have color and alpha.
        // In real-world usage with larger images, corners will better preserve their colors.
        let tl_corner = bleed_img.get_pixel(0, 0);
        assert!(
            tl_corner[0] > 0 || tl_corner[1] > 0 || tl_corner[2] > 0,
            "Top-left corner should have some color"
        );
        assert!(tl_corner[3] == 255, "Alpha should be preserved");

        let tr_corner = bleed_img.get_pixel(3, 0);
        assert!(
            tr_corner[0] > 0 || tr_corner[1] > 0 || tr_corner[2] > 0,
            "Top-right corner should have some color"
        );
        assert!(tr_corner[3] == 255, "Alpha should be preserved");

        let bl_corner = bleed_img.get_pixel(0, 3);
        assert!(
            bl_corner[0] > 0 || bl_corner[1] > 0 || bl_corner[2] > 0,
            "Bottom-left corner should have some color"
        );
        assert!(bl_corner[3] == 255, "Alpha should be preserved");

        let br_corner = bleed_img.get_pixel(3, 3);
        assert!(
            br_corner[0] > 0 || br_corner[1] > 0 || br_corner[2] > 0,
            "Bottom-right corner should have some color"
        );
        assert!(br_corner[3] == 255, "Alpha should be preserved");

        // Verify original image is in center (should be exact)
        assert_eq!(bleed_img.get_pixel(1, 1), &Rgba([255, 0, 0, 255])); // Original top-left
        assert_eq!(bleed_img.get_pixel(2, 1), &Rgba([0, 255, 0, 255])); // Original top-right
        assert_eq!(bleed_img.get_pixel(1, 2), &Rgba([0, 0, 255, 255])); // Original bottom-left
        assert_eq!(bleed_img.get_pixel(2, 2), &Rgba([255, 255, 0, 255])); // Original bottom-right
    }

    #[test]
    fn test_top_edge_replication() {
        // Create a 3x2 image with red top edge
        let mut img = ImageBuffer::new(3, 2);
        img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        img.put_pixel(1, 0, Rgba([255, 0, 0, 255]));
        img.put_pixel(2, 0, Rgba([255, 0, 0, 255]));
        img.put_pixel(0, 1, Rgba([0, 0, 0, 255]));
        img.put_pixel(1, 1, Rgba([0, 0, 0, 255]));
        img.put_pixel(2, 1, Rgba([0, 0, 0, 255]));

        let bleed_img = apply_bleed_to_thumbnail(&img, 2);

        // Check that top edge bleed area is predominantly red (with blur tolerance)
        // Since blur will blend with the black bottom row, we verify red channel dominates
        // For small images (3x2), blur creates significant blending
        for x in 2..5 {
            let pixel = bleed_img.get_pixel(x, 0);
            assert!(
                pixel[0] > pixel[1] && pixel[0] > pixel[2] && pixel[0] > 50,
                "Top edge bleed should be predominantly red at ({}, 0), got [{}, {}, {}]",
                x,
                pixel[0],
                pixel[1],
                pixel[2]
            );
            assert!(pixel[3] == 255, "Alpha should be preserved");

            let pixel = bleed_img.get_pixel(x, 1);
            assert!(
                pixel[0] > pixel[1] && pixel[0] > pixel[2] && pixel[0] > 50,
                "Top edge bleed should be predominantly red at ({}, 1), got [{}, {}, {}]",
                x,
                pixel[0],
                pixel[1],
                pixel[2]
            );
            assert!(pixel[3] == 255, "Alpha should be preserved");
        }
    }

    #[test]
    fn test_left_edge_replication() {
        // Create a 2x3 image with red left edge
        let mut img = ImageBuffer::new(2, 3);
        img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        img.put_pixel(0, 1, Rgba([255, 0, 0, 255]));
        img.put_pixel(0, 2, Rgba([255, 0, 0, 255]));
        img.put_pixel(1, 0, Rgba([0, 0, 0, 255]));
        img.put_pixel(1, 1, Rgba([0, 0, 0, 255]));
        img.put_pixel(1, 2, Rgba([0, 0, 0, 255]));

        let bleed_img = apply_bleed_to_thumbnail(&img, 2);

        // Check that left edge bleed area is predominantly red (with blur tolerance)
        // Since blur will blend with the black right column, we verify red channel dominates
        // For small images (2x3), blur creates significant blending
        for y in 2..5 {
            let pixel = bleed_img.get_pixel(0, y);
            assert!(
                pixel[0] > pixel[1] && pixel[0] > pixel[2] && pixel[0] > 50,
                "Left edge bleed should be predominantly red at (0, {}), got [{}, {}, {}]",
                y,
                pixel[0],
                pixel[1],
                pixel[2]
            );
            assert!(pixel[3] == 255, "Alpha should be preserved");

            let pixel = bleed_img.get_pixel(1, y);
            assert!(
                pixel[0] > pixel[1] && pixel[0] > pixel[2] && pixel[0] > 50,
                "Left edge bleed should be predominantly red at (1, {}), got [{}, {}, {}]",
                y,
                pixel[0],
                pixel[1],
                pixel[2]
            );
            assert!(pixel[3] == 255, "Alpha should be preserved");
        }
    }

    const CARD_BLUE: Rgba<u8> = Rgba([20, 40, 200, 255]);
    const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
    const TRANSPARENT: Rgba<u8> = Rgba([0, 0, 0, 0]);

    /// Build a rounded-rectangle "card": `fill` inside the rounded rect,
    /// `outside` in the four corners. With `antialias` the arc is blended over
    /// a pixel of coverage, the way a real card scan's corner looks.
    fn rounded_card(
        width: u32,
        height: u32,
        radius: u32,
        fill: Rgba<u8>,
        outside: Rgba<u8>,
        antialias: bool,
    ) -> ImageBuffer<Rgba<u8>, Vec<u8>> {
        let r = radius as f32;
        ImageBuffer::from_fn(width, height, |x, y| {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let cx = px.clamp(r, width as f32 - r);
            let cy = py.clamp(r, height as f32 - r);
            let distance = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();

            if !antialias {
                return if distance <= r { fill } else { outside };
            }

            let coverage = (r + 0.5 - distance).clamp(0.0, 1.0);
            let mut blended = Rgba([0u8; 4]);
            for c in 0..4 {
                blended[c] = (fill[c] as f32 * coverage + outside[c] as f32 * (1.0 - coverage))
                    .round() as u8;
            }
            blended
        })
    }

    #[test]
    fn test_detects_transparent_rounded_corners() {
        let card = rounded_card(100, 140, 10, CARD_BLUE, TRANSPARENT, true);
        let background = detect_corner_background(&card).expect("transparent corners detected");
        assert_eq!(background, CornerBackground::Transparent);
        let radius = detect_corner_radius(&card, background).expect("radius measured");
        assert!(
            (radius - 10.0).abs() < 1.0,
            "radius should recover the 10 px arc, got {radius}"
        );
    }

    #[test]
    fn test_detects_white_rounded_corners() {
        let card = rounded_card(100, 140, 10, CARD_BLUE, WHITE, true);
        let background = detect_corner_background(&card).expect("white corners detected");
        assert_eq!(background, CornerBackground::Color([255, 255, 255]));
        let radius = detect_corner_radius(&card, background).expect("radius measured");
        assert!(
            (radius - 10.0).abs() < 1.0,
            "radius should recover the 10 px arc, got {radius}"
        );
    }

    #[test]
    fn test_square_rounded_corners_fills_corners_with_card_art() {
        let card = rounded_card(100, 140, 10, CARD_BLUE, WHITE, false);

        let squared = square_rounded_corners(&card).expect("rounded corners squared");

        for &(x, y) in &[(0, 0), (99, 0), (0, 139), (99, 139), (3, 2), (96, 137)] {
            assert_eq!(
                squared.get_pixel(x, y),
                &CARD_BLUE,
                "corner pixel ({}, {}) should carry card art",
                x,
                y
            );
        }
    }

    /// The real failure mode: at print resolution the arc is anti-aliased, so
    /// pixels near it are part background. None of that may survive, or it
    /// prints as a pale wedge right at the cut line.
    #[test]
    fn test_square_rounded_corners_leaves_no_pale_fringe() {
        for background in [WHITE, TRANSPARENT] {
            // 745x1040 is a 300 DPI 63x88 mm card; ~3 mm corners are ~35 px
            let card = rounded_card(745, 1040, 35, CARD_BLUE, background, true);
            let squared = square_rounded_corners(&card).expect("rounded corners squared");

            for (x, y, pixel) in squared.enumerate_pixels() {
                assert!(
                    pixel[3] == 255 && pixel[2] > pixel[0] && pixel[2] > pixel[1],
                    "pixel ({}, {}) still carries background, got {:?}",
                    x,
                    y,
                    pixel
                );
            }
        }
    }

    #[test]
    fn test_square_rounded_corners_leaves_card_interior_alone() {
        let mut card = rounded_card(100, 140, 10, CARD_BLUE, TRANSPARENT, true);
        // A distinctive pixel well inside the arc must survive untouched
        card.put_pixel(30, 40, Rgba([1, 2, 3, 255]));

        let squared = square_rounded_corners(&card).expect("rounded corners squared");

        assert_eq!(squared.get_pixel(30, 40), &Rgba([1, 2, 3, 255]));
        assert_eq!(squared.get_pixel(50, 0), card.get_pixel(50, 0));
        assert_eq!(squared.get_pixel(0, 70), card.get_pixel(0, 70));
    }

    #[test]
    fn test_square_rounded_corners_ignores_square_images() {
        // Artwork running to the edge: nothing to square off
        let art = ImageBuffer::from_fn(100, 140, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        assert!(square_rounded_corners(&art).is_none());
    }

    #[test]
    fn test_square_rounded_corners_ignores_uniform_border() {
        // A black-bordered card with square corners: the corner colour runs
        // along the whole edge, so it is a border, not a corner background
        let card = ImageBuffer::from_fn(100, 140, |x, y| {
            if x < 6 || y < 6 || x >= 94 || y >= 134 {
                Rgba([0, 0, 0, 255])
            } else {
                Rgba([200, 180, 120, 255])
            }
        });
        assert!(square_rounded_corners(&card).is_none());
    }

    #[test]
    fn test_bleed_corner_is_card_art_not_background() {
        let card = rounded_card(100, 140, 10, CARD_BLUE, WHITE, true);

        let bled = apply_bleed_to_thumbnail(&card, 8);

        assert_eq!(bled.dimensions(), (116, 156));
        // Every corner of the bleed region must come from the card, not from
        // the white that used to sit outside the arc
        for &(x, y) in &[(0, 0), (115, 0), (0, 155), (115, 155)] {
            let pixel = bled.get_pixel(x, y);
            assert!(
                pixel[2] > pixel[0] && pixel[2] > pixel[1],
                "bleed corner ({}, {}) should be card blue, got {:?}",
                x,
                y,
                pixel
            );
        }
    }

    #[test]
    fn test_calculate_bleed_pixels_from_dimensions_300dpi() {
        // Card: 63mm × 88mm, Bleed: 3mm, Image: 744×1039 (300 DPI)
        let (bleed_x, bleed_y) =
            calculate_bleed_pixels_from_dimensions(3.0, (63.0, 88.0), (744, 1039));
        // (3/63) * 744 = 35.43 ≈ 35
        // (3/88) * 1039 = 35.42 ≈ 35
        assert_eq!(bleed_x, 35);
        assert_eq!(bleed_y, 35);
    }

    #[test]
    fn test_calculate_bleed_pixels_from_dimensions_403dpi() {
        // Card: 63mm × 88mm, Bleed: 3mm, Image: 1000×1397 (403 DPI)
        let (bleed_x, bleed_y) =
            calculate_bleed_pixels_from_dimensions(3.0, (63.0, 88.0), (1000, 1397));
        // (3/63) * 1000 = 47.62 ≈ 48
        // (3/88) * 1397 = 47.65 ≈ 48
        assert_eq!(bleed_x, 48);
        assert_eq!(bleed_y, 48);
    }

    #[test]
    fn test_calculate_bleed_pixels_from_dimensions_zero_bleed() {
        // Card: 63mm × 88mm, Bleed: 0mm, Image: 744×1039
        let (bleed_x, bleed_y) =
            calculate_bleed_pixels_from_dimensions(0.0, (63.0, 88.0), (744, 1039));
        assert_eq!(bleed_x, 0);
        assert_eq!(bleed_y, 0);
    }

    #[test]
    fn test_calculate_bleed_pixels_from_dimensions_rectangular_card() {
        // Non-square card: 50mm × 100mm, Bleed: 2mm, Image: 600×1200
        let (bleed_x, bleed_y) =
            calculate_bleed_pixels_from_dimensions(2.0, (50.0, 100.0), (600, 1200));
        // (2/50) * 600 = 24
        // (2/100) * 1200 = 24
        assert_eq!(bleed_x, 24);
        assert_eq!(bleed_y, 24);
    }

    #[test]
    fn test_calculate_bleed_pixels_from_dimensions_high_dpi() {
        // Very high DPI image: Card: 63mm × 88mm, Bleed: 3mm, Image: 1488×2078 (600 DPI)
        let (bleed_x, bleed_y) =
            calculate_bleed_pixels_from_dimensions(3.0, (63.0, 88.0), (1488, 2078));
        // (3/63) * 1488 = 70.86 ≈ 71
        // (3/88) * 2078 = 70.84 ≈ 71
        assert_eq!(bleed_x, 71);
        assert_eq!(bleed_y, 71);
    }

    #[test]
    fn test_calculate_bleed_pixels_from_dimensions_small_image() {
        // Small/low-res image: Card: 63mm × 88mm, Bleed: 3mm, Image: 200×279 (approx 81 DPI)
        let (bleed_x, bleed_y) =
            calculate_bleed_pixels_from_dimensions(3.0, (63.0, 88.0), (200, 279));
        // (3/63) * 200 = 9.52 ≈ 10
        // (3/88) * 279 = 9.51 ≈ 10
        assert_eq!(bleed_x, 10);
        assert_eq!(bleed_y, 10);
    }
}
