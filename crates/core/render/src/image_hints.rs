//! The data `DeferredInlayMarkerRegistry.applyAssetImageHints` (`src/ts/process/files/inlayRenderSource.ts:58-72`)
//! puts on an `<img>` whose `src` is a remembered asset image, keyed by that `src`.
//!
//! What the function reads from the element itself (`srcset`, a `picture` with a `source[srcset]`, the `width` and
//! `height` attributes, the inline `width`, `height`, `contain`, `contain-intrinsic-size` and `content-visibility`,
//! an existing `data-risu-image-size`, the two custom properties and `data-risu-inlay-slot`) and the registry's slot
//! counter stay with the WebView; this is the rest.

use crate::error::Result;
use crate::meter::Meter;
use crate::utils::{s, units_of, Units};
use risunest_ir::{Budget, Text};
use std::collections::HashMap;

/// A `BlobImageSource` (`src/ts/storage/blobStore.ts:90-97`) given to `rememberAssetImage`: the fields the hints read.
#[derive(Debug)]
pub struct AssetImage {
    pub url: Text,
    pub content_hash: Text,
    pub width: Option<f64>,
    pub height: Option<f64>,
}

/// The attributes `prepareImageReservation` (`src/ts/process/files/imageGeometryRender.ts:33-41`) writes.
#[derive(Debug, PartialEq)]
pub struct ImageReservation {
    /// `data-risu-image-size`: `"<width> <height>"`.
    pub size: Text,
    /// `--risu-image-width`: `"<width>px"`.
    pub width: Text,
    /// `--risu-image-height`: `"<height>px"`.
    pub height: Text,
}

/// The hints for every `<img>` whose `src` attribute equals `src`.
#[derive(Debug)]
pub struct ImageHint {
    pub src: Text,
    /// The index in the remembered images of the source the registry keeps for `src`, the last one remembered: its
    /// `url`, metadata and dimensions are what `register` stores.
    pub image: usize,
    /// The `width` and `height` attributes `applyImageDimensionHints` writes, as `String(n)` prints them, when the
    /// source has valid dimensions.
    pub dimensions: Option<(Text, Text)>,
    /// Present with the dimensions when the WebView supports the reservation.
    pub reservation: Option<ImageReservation>,
    /// The id `register` takes: `asset:<contentHash>`.
    pub inlay_id: Text,
}

/// `validImageDimensions` (`src/ts/storage/imageGeometry.ts:15-18`).
fn valid_dimensions(width: Option<f64>, height: Option<f64>) -> Option<(u64, u64)> {
    let valid = |value: Option<f64>| value.filter(|value| value.fract() == 0.0 && *value > 0.0 && *value <= 4294967295.0).map(|value| value as u64);
    Some((valid(width)?, valid(height)?))
}

/// The hint table for `images` in the order `rememberAssetImage` calls received them. A `Map` keyed by `url` keeps the
/// first insertion's position and the last value, so a repeated `url` keeps its first place and its last source.
/// `image_reservation` is `supportsImageReservation()` of the WebView (`imageGeometryRender.ts:23-26`).
pub fn asset_image_hints(images: &[AssetImage], image_reservation: bool, budget: &Budget) -> Result<Vec<ImageHint>> {
    let meter = Meter::new(budget);
    let mut order: Vec<Units> = Vec::new();
    let mut latest: HashMap<Units, usize> = HashMap::new();
    for (index, image) in images.iter().enumerate() {
        let url = units_of(&image.url);
        meter.work(url.len() + 1)?;
        meter.alloc(4 * url.len() + 32)?;
        if latest.insert(url.clone(), index).is_none() { order.push(url); }
    }
    let mut hints = Vec::with_capacity(order.len());
    for url in order {
        let index = latest[&url];
        let image = &images[index];
        let text = |value: String| Text::from_str(&value, budget);
        let size = valid_dimensions(image.width, image.height);
        let dimensions = match size {
            Some((width, height)) => Some((text(width.to_string())?, text(height.to_string())?)),
            None => None,
        };
        let reservation = match size.filter(|_| image_reservation) {
            Some((width, height)) => Some(ImageReservation {
                size: text(format!("{width} {height}"))?,
                width: text(format!("{width}px"))?,
                height: text(format!("{height}px"))?,
            }),
            None => None,
        };
        let inlay_id = [s("asset:"), units_of(&image.content_hash)].concat();
        meter.text(inlay_id.len())?;
        meter.work(inlay_id.len() + 64)?;
        hints.push(ImageHint { src: Text::from_units(&url, budget)?, image: index, dimensions, reservation, inlay_id: Text::from_units(&inlay_id, budget)? });
    }
    meter.finish()?;
    Ok(hints)
}
