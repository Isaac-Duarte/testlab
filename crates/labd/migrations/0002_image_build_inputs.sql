-- Track all source images (installer ISOs, virtio-win drivers, cloud base images)
-- used to build a golden image, rather than only a single scalar `built_from`.
CREATE TABLE image_build_inputs (
    image_id        TEXT NOT NULL REFERENCES images(id) ON DELETE CASCADE,
    source_image_id TEXT NOT NULL,
    PRIMARY KEY (image_id, source_image_id)
);

CREATE INDEX image_build_inputs_source ON image_build_inputs (source_image_id);

INSERT INTO image_build_inputs (image_id, source_image_id)
SELECT id, built_from
FROM images
WHERE built_from IS NOT NULL
ON CONFLICT DO NOTHING;
