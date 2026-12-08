//! Where a new machine's disk comes from. The real catalog (ISO downloads, golden images)
//! is WP-08/WP-09; until then [`NoImages`] makes create fail with a clear message.

use lab_core::{LabResult, OsFamily};

/// Host paths for a machine's base image / install media (see `lab_core::CreateSpec`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedMedia {
    pub base_image: Option<String>,
    pub install_media: Vec<String>,
}

pub trait ImageCatalog: Send + Sync {
    /// `Ok(None)` = nothing available for this OS variant.
    fn resolve(&self, os: &OsFamily, os_variant: &str) -> LabResult<Option<ResolvedMedia>>;
}

/// Stub until the image library (WP-08) lands.
pub struct NoImages;

impl ImageCatalog for NoImages {
    fn resolve(&self, _: &OsFamily, _: &str) -> LabResult<Option<ResolvedMedia>> {
        Ok(None)
    }
}

/// Resolves every variant to a fake path. Only for tests and `dev_fake_provider`.
pub struct FakeImages;

impl ImageCatalog for FakeImages {
    fn resolve(&self, _: &OsFamily, os_variant: &str) -> LabResult<Option<ResolvedMedia>> {
        Ok(Some(ResolvedMedia {
            base_image: Some(format!("/fake/images/{os_variant}.qcow2")),
            install_media: vec![],
        }))
    }
}

pub const NO_IMAGE_HINT: &str = "Image library arrives in a later release";
