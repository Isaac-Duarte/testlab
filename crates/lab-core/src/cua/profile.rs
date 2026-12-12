//! MCP tool surface profiles (`full`, `cua`, `infra`).

api_type! {
    /// Selectable MCP tool catalog profile (`?profile=full|cua|infra`).
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum McpProfile {
        /// Full tool catalog (all tools; default for backward compatibility).
        #[default]
        Full,
        /// Focused Computer-Use Agent surface (guest vision/input/UI tree + VM lifecycle/snapshots).
        Cua,
        /// Infrastructure & operations surface (nodes, images, software packs, runbooks, networking).
        Infra,
    }
}

impl McpProfile {
    /// Wire name (`"full"`, `"cua"`, or `"infra"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Cua => "cua",
            Self::Infra => "infra",
        }
    }
}

impl std::fmt::Display for McpProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for McpProfile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "cua" => Ok(Self::Cua),
            "infra" => Ok(Self::Infra),
            other => Err(format!(
                "unknown MCP profile '{other}' (expected full, cua, or infra)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_profile_parse_and_serde_round_trip() {
        assert_eq!(McpProfile::default(), McpProfile::Full);
        for (p, wire) in [
            (McpProfile::Full, "full"),
            (McpProfile::Cua, "cua"),
            (McpProfile::Infra, "infra"),
        ] {
            assert_eq!(p.as_str(), wire);
            assert_eq!(wire.parse::<McpProfile>().unwrap(), p);
            let json = serde_json::to_string(&p).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<McpProfile>(&json).unwrap(), p);
        }
        assert!("unknown".parse::<McpProfile>().is_err());
    }
}
