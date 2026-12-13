//! Shared validation helpers for machine tags, compute node placement labels, and group slugs.

use crate::{LabError, LabResult};

/// Maximum number of tags allowed on a single machine.
pub const MAX_MACHINE_TAGS: usize = 16;

/// Maximum byte length of a single machine tag.
pub const MAX_MACHINE_TAG_LEN: usize = 32;

/// Maximum number of placement labels allowed on a node, image, pack, or machine request.
pub const MAX_NODE_LABELS: usize = 32;

/// Maximum byte length of a single node placement label.
pub const MAX_NODE_LABEL_LEN: usize = 48;

/// Maximum byte length of a group slug (`^[a-z0-9][a-z0-9-]{0,47}$`).
pub const MAX_GROUP_SLUG_LEN: usize = 48;

/// Validate and normalize a single machine tag (`^[a-z0-9][a-z0-9._-]{0,31}$`).
///
/// Trims surrounding whitespace and lowercases ASCII characters so filter queries and stored tags
/// match consistently.
pub fn validate_machine_tag(tag: &str) -> LabResult<String> {
    let normalized = tag.trim().to_ascii_lowercase();
    let bytes = normalized.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MACHINE_TAG_LEN {
        return Err(LabError::invalid(
            format!("Tag must be 1 to {MAX_MACHINE_TAG_LEN} characters"),
            Some("Use lowercase letters, digits, hyphens, underscores, or dots (e.g. 'qa-env')."),
        )
        .on_field("tags"));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(LabError::invalid(
            format!("Tag '{normalized}' must start with a letter or digit"),
            Some("Use lowercase letters, digits, hyphens, underscores, or dots (e.g. 'qa-env')."),
        )
        .on_field("tags"));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.'))
    {
        return Err(LabError::invalid(
            format!("Tag '{normalized}' contains invalid characters"),
            Some("Only ASCII letters, digits, '-', '_', and '.' are allowed."),
        )
        .on_field("tags"));
    }
    Ok(normalized)
}

/// Validate, normalize, and deduplicate a list of machine tags (at most [`MAX_MACHINE_TAGS`]).
pub fn validate_machine_tags(tags: &[String]) -> LabResult<Vec<String>> {
    if tags.len() > MAX_MACHINE_TAGS {
        return Err(LabError::invalid(
            format!("At most {MAX_MACHINE_TAGS} tags per machine"),
            None,
        )
        .on_field("tags"));
    }
    let mut cleaned = Vec::with_capacity(tags.len());
    for raw in tags {
        let tag = validate_machine_tag(raw)?;
        if !cleaned.iter().any(|existing| existing == &tag) {
            cleaned.push(tag);
        }
    }
    Ok(cleaned)
}

/// Validate, trim, and deduplicate a list of compute node placement labels (at most
/// [`MAX_NODE_LABELS`], each 1..=[`MAX_NODE_LABEL_LEN`] ASCII characters from `[A-Za-z0-9._-:=/]`).
pub fn validate_node_labels(labels: &[String]) -> LabResult<Vec<String>> {
    if labels.len() > MAX_NODE_LABELS {
        return Err(
            LabError::invalid(format!("At most {MAX_NODE_LABELS} labels allowed"), None)
                .on_field("node_labels"),
        );
    }
    let mut cleaned = Vec::with_capacity(labels.len());
    for item in labels {
        let t = item.trim();
        if t.is_empty()
            || t.len() > MAX_NODE_LABEL_LEN
            || !t
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-:=/".contains(c))
        {
            return Err(LabError::invalid(
                format!("Label \"{t}\" is not valid"),
                Some("Use 1-48 ASCII letters, digits, or ._-:=/ characters."),
            )
            .on_field("node_labels"));
        }
        if !cleaned.iter().any(|existing| existing == t) {
            cleaned.push(t.to_owned());
        }
    }
    Ok(cleaned)
}

/// Validate a group slug (`^[a-z0-9][a-z0-9-]{0,47}$`).
pub fn validate_group_slug(slug: &str) -> LabResult<String> {
    let trimmed = slug.trim();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_GROUP_SLUG_LEN {
        return Err(LabError::invalid(
            format!("Group slug must be 1 to {MAX_GROUP_SLUG_LEN} characters"),
            Some(
                "Use lowercase ASCII letters, digits, and hyphens starting with a letter or digit.",
            ),
        )
        .on_field("slug"));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(LabError::invalid(
            format!("Group slug '{trimmed}' must start with a lowercase letter or digit"),
            Some("Use lowercase ASCII letters, digits, and hyphens (e.g. 'security-qa')."),
        )
        .on_field("slug"));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(LabError::invalid(
            format!("Group slug '{trimmed}' contains invalid characters"),
            Some("Only lowercase ASCII letters, digits, and '-' are allowed."),
        )
        .on_field("slug"));
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_dedups_machine_tags() {
        let tags =
            validate_machine_tags(&[" QA-Env ".into(), "release_1.2".into(), "qa-env".into()])
                .unwrap();
        assert_eq!(tags, vec!["qa-env", "release_1.2"]);

        assert!(validate_machine_tags(&[String::new()]).is_err());
        assert!(validate_machine_tags(&["-leading".into()]).is_err());
        assert!(validate_machine_tags(&["bad space".into()]).is_err());
        assert!(validate_machine_tags(&["a".repeat(33)]).is_err());

        let too_many: Vec<String> = (0..=MAX_MACHINE_TAGS).map(|i| format!("t{i}")).collect();
        assert!(validate_machine_tags(&too_many).is_err());
    }

    #[test]
    fn validates_and_dedups_node_labels() {
        let labels = validate_node_labels(&[
            " gpu=rtx4090 ".into(),
            "tier:fast".into(),
            "rack/a-1".into(),
            "gpu=rtx4090".into(),
        ])
        .unwrap();
        assert_eq!(labels, vec!["gpu=rtx4090", "tier:fast", "rack/a-1"]);

        assert!(validate_node_labels(&[String::new()]).is_err());
        assert!(validate_node_labels(&["bad label".into()]).is_err());
        assert!(validate_node_labels(&["x".repeat(49)]).is_err());

        let too_many: Vec<String> = (0..=MAX_NODE_LABELS).map(|i| format!("l{i}")).collect();
        assert!(validate_node_labels(&too_many).is_err());
    }

    #[test]
    fn validates_group_slugs() {
        assert_eq!(validate_group_slug("qa-team-1").unwrap(), "qa-team-1");
        assert!(validate_group_slug("").is_err());
        assert!(validate_group_slug("QA-Team").is_err());
        assert!(validate_group_slug("-bad").is_err());
        assert!(validate_group_slug("bad_slug").is_err());
        assert!(validate_group_slug(&"a".repeat(49)).is_err());
    }
}
