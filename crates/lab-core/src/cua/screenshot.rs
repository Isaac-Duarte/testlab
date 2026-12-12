//! Screenshot encoding formats, crop regions, query parameters, and coordinate metadata.

use utoipa::IntoParams;

use crate::{LabError, LabResult};

api_type! {
    /// Rectangular region in full-screen framebuffer pixel coordinates.
    #[derive(Copy, Eq, Hash)]
    pub struct CropRegion {
        /// Crop origin X in full-screen pixels.
        pub x: u32,
        /// Crop origin Y in full-screen pixels.
        pub y: u32,
        /// Region width in pixels.
        pub w: u32,
        /// Region height in pixels.
        pub h: u32,
    }

    /// Lossless image encoding format for guest screenshots.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum ScreenshotFormat {
        /// Lossless PNG (`image/png`, default).
        #[default]
        Png,
        /// Lossless WebP (`image/webp`).
        Webp,
    }

    /// Query parameters for `GET /api/machines/{id}/screenshot`.
    #[derive(Default, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct ScreenshotQuery {
        /// Compact crop region `"x,y,w,h"` in full-screen pixels (alternative to `x`/`y`/`w`/`h`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub region: Option<String>,
        /// When `true`, overlay 50px/100px alignment grid lines and full-screen coordinate labels.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub grid: Option<bool>,
        /// Optional maximum long-edge pixel dimension for aspect-preserving downscaling (e.g. `1280`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_long_edge: Option<u32>,
        /// Output image format (`png` or `webp`; defaults to `png`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub format: Option<ScreenshotFormat>,
        /// When `true`, suppresses CUA trajectory event emission for background UI previews.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub preview: Option<bool>,
        /// Legacy crop origin X in full-screen pixels (paired with `y`, `w`, and `h`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub x: Option<u32>,
        /// Legacy crop origin Y in full-screen pixels (paired with `x`, `w`, and `h`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub y: Option<u32>,
        /// Legacy crop width in pixels (paired with `x`, `y`, and `h`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub w: Option<u32>,
        /// Legacy crop height in pixels (paired with `x`, `y`, and `w`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub h: Option<u32>,
    }

    /// Authoritative coordinate and encoding metadata accompanying a captured screenshot.
    pub struct ScreenshotMeta {
        /// Returned image width in pixels (after any crop and optional downscale).
        pub width: u32,
        /// Returned image height in pixels (after any crop and optional downscale).
        pub height: u32,
        /// Full uncropped physical framebuffer width in pixels.
        pub full_width: u32,
        /// Full uncropped physical framebuffer height in pixels.
        pub full_height: u32,
        /// Full uncropped logical (`1x`) display width in pixels.
        pub logical_width: u32,
        /// Full uncropped logical (`1x`) display height in pixels.
        pub logical_height: u32,
        /// Display pixel scale factor (`full_width / logical_width`, e.g. `1.0` or `2.0`).
        pub scale_factor: f32,
        /// Crop origin X in full-screen pixels (`0` when uncropped).
        pub crop_x: u32,
        /// Crop origin Y in full-screen pixels (`0` when uncropped).
        pub crop_y: u32,
        /// Encoded image format (`png` or `webp`).
        #[serde(default)]
        pub format: ScreenshotFormat,
    }
}

impl ScreenshotFormat {
    /// Wire name (`"png"` or `"webp"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    /// MIME `Content-Type` header value (`"image/png"` or `"image/webp"`).
    #[must_use]
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Webp => "image/webp",
        }
    }
}

impl std::fmt::Display for ScreenshotFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ScreenshotFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "png" => Ok(Self::Png),
            "webp" => Ok(Self::Webp),
            other => Err(format!(
                "unknown screenshot format '{other}' (expected png or webp)"
            )),
        }
    }
}

impl CropRegion {
    /// Validate that this crop region has non-zero dimensions and does not overflow `u32`.
    pub fn validate(&self) -> LabResult<()> {
        if self.w == 0 || self.h == 0 {
            return Err(LabError::invalid(
                format!(
                    "Invalid crop region ({},{},{}x{}): width and height must be positive",
                    self.x, self.y, self.w, self.h
                ),
                Some("Pass positive width and height values for crop regions."),
            )
            .on_field("region"));
        }
        if self.x.checked_add(self.w).is_none() || self.y.checked_add(self.h).is_none() {
            return Err(LabError::invalid(
                format!(
                    "Invalid crop region ({},{},{}x{}): coordinates overflow u32",
                    self.x, self.y, self.w, self.h
                ),
                Some("Ensure x + w and y + h fit within 32-bit unsigned integer bounds."),
            )
            .on_field("region"));
        }
        Ok(())
    }

    /// Parse a comma-separated `"x,y,w,h"` crop string into a validated [`CropRegion`].
    pub fn parse_csv(spec: &str) -> LabResult<Self> {
        let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Err(LabError::invalid(
                format!("Invalid region {spec:?}: expected four comma-separated integers x,y,w,h"),
                Some("Pass region as \"x,y,w,h\" (for example \"100,100,400,300\")."),
            )
            .on_field("region"));
        }
        let parse_u32 = |s: &str| {
            s.parse::<u32>().map_err(|_| {
                LabError::invalid(
                    format!("Invalid unsigned integer {s:?} in region {spec:?}"),
                    Some("Pass non-negative integer coordinates x,y,w,h."),
                )
                .on_field("region")
            })
        };
        let region = Self {
            x: parse_u32(parts[0])?,
            y: parse_u32(parts[1])?,
            w: parse_u32(parts[2])?,
            h: parse_u32(parts[3])?,
        };
        region.validate()?;
        Ok(region)
    }
}

impl ScreenshotQuery {
    /// Resolve either `region` (`"x,y,w,h"`) or legacy `(x, y, w, h)` parameters into a [`CropRegion`].
    pub fn resolve_crop(&self) -> LabResult<Option<CropRegion>> {
        let has_legacy =
            self.x.is_some() || self.y.is_some() || self.w.is_some() || self.h.is_some();
        if let Some(region) = self.region.as_deref() {
            if has_legacy {
                return Err(LabError::invalid(
                    "Specify either `region` or `x`/`y`/`w`/`h`, not both",
                    Some("Use `region=x,y,w,h` or the four `x`, `y`, `w`, `h` parameters."),
                )
                .on_field("region"));
            }
            return CropRegion::parse_csv(region).map(Some);
        }
        match (self.x, self.y, self.w, self.h) {
            (None, None, None, None) => Ok(None),
            (Some(x), Some(y), Some(w), Some(h)) => {
                let region = CropRegion { x, y, w, h };
                region.validate()?;
                Ok(Some(region))
            }
            _ => Err(LabError::invalid(
                "Crop requires all four query parameters: x, y, w, and h",
                Some(
                    "Provide x, y, w, and h together (e.g. ?x=100&y=100&w=400&h=300), or use ?region=100,100,400,300.",
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_format_and_region_parsing() {
        assert_eq!(ScreenshotFormat::Png.content_type(), "image/png");
        assert_eq!(ScreenshotFormat::Webp.content_type(), "image/webp");
        assert_eq!(
            "webp".parse::<ScreenshotFormat>().unwrap(),
            ScreenshotFormat::Webp
        );
        assert!("jpeg".parse::<ScreenshotFormat>().is_err());

        let q = ScreenshotQuery {
            region: Some("10,20,300,200".into()),
            grid: Some(true),
            max_long_edge: Some(1280),
            format: Some(ScreenshotFormat::Webp),
            ..Default::default()
        };
        assert_eq!(
            q.resolve_crop().unwrap(),
            Some(CropRegion {
                x: 10,
                y: 20,
                w: 300,
                h: 200
            })
        );

        let conflicting = ScreenshotQuery {
            region: Some("1,2,3,4".into()),
            x: Some(1),
            ..Default::default()
        };
        assert!(conflicting.resolve_crop().is_err());

        // Zero-area and u32-overflowing crop regions must be rejected.
        for bad in [
            "0,0,0,10",
            "0,0,10,0",
            "4294967295,0,1,10",
            "0,4294967295,10,1",
        ] {
            assert!(CropRegion::parse_csv(bad).is_err(), "{bad} should fail");
        }
        let legacy_overflow = ScreenshotQuery {
            x: Some(u32::MAX),
            y: Some(0),
            w: Some(10),
            h: Some(10),
            ..Default::default()
        };
        assert!(legacy_overflow.resolve_crop().is_err());
        let legacy_zero = ScreenshotQuery {
            x: Some(0),
            y: Some(0),
            w: Some(0),
            h: Some(10),
            ..Default::default()
        };
        assert!(legacy_zero.resolve_crop().is_err());
    }
}
